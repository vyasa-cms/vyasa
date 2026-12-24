#![allow(clippy::expect_used, clippy::unwrap_used)]
use super::*;
use crate::harness::sarathi::tests::{anthropic, Scripted};
use crate::harness::sarathi::{run_policed, Wire};
use sarathi_core::driver::ModelProfile;
use serde_json::json;
use std::collections::BTreeMap;

impl Drive for &Scripted {
    async fn drive<W: WrapCaller>(
        self,
        policy: Policy,
        wrap: W,
        spec: &AgentSpec<'_>,
        toolbox: &mut dyn Toolbox,
    ) -> Result<AgentOutcome, AppError> {
        let profile = ModelProfile::native();
        let caller = wrap.wrap(self);
        run_policed(
            caller,
            profile,
            "anthropic",
            policy,
            &NoSink,
            spec,
            toolbox,
            false,
        )
        .await
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Off,
    Cap,
}

/// An account in memory: a switch, and a cap counted in calls.
#[derive(Default)]
struct Account {
    off: Mutex<bool>,
    /// Switches off while the first model call runs.
    off_in_call: bool,
    /// Calls the cap has room for; `None` is no cap.
    room: Option<usize>,
    unreadable: bool,
    held: Mutex<Vec<Ceiling>>,
    settled: Mutex<Vec<(i64, Billed)>>,
}

impl Allowance for Account {
    type Stop = Why;

    fn may_go_on(&self) -> BoxFuture<'_, Result<Option<Why>, AppError>> {
        let out = if self.unreadable {
            Err(config("no database"))
        } else {
            Ok(self.off.lock().unwrap().then_some(Why::Off))
        };
        Box::pin(std::future::ready(out))
    }

    fn reserve(&self, call: Ceiling) -> BoxFuture<'_, Result<Reserved<Why>, AppError>> {
        let mut held = self.held.lock().unwrap();
        // Knows the cap only: the runner itself must ask about the switch.
        let out = if self.room.is_some_and(|room| held.len() >= room) {
            Reserved::Refused(Why::Cap)
        } else {
            held.push(call);
            Reserved::Held(i64::try_from(held.len()).unwrap())
        };
        Box::pin(std::future::ready(Ok(out)))
    }

    fn settle(&self, reservation: i64, billed: Billed) -> BoxFuture<'_, Result<(), AppError>> {
        self.settled.lock().unwrap().push((reservation, billed));
        if self.off_in_call {
            *self.off.lock().unwrap() = true;
        }
        Box::pin(std::future::ready(Ok(())))
    }
}

/// A site that keeps one write per key, as the action store does.
#[derive(Default)]
struct Site<'a> {
    writes: BTreeMap<String, String>,
    /// Every tool call that reached the site.
    calls: Vec<String>,
    /// Switches this account off during the first call.
    switches_off: Option<&'a Account>,
    fail_next_write: bool,
}

fn tool(name: &'static str, effect: Effect) -> AgentTool {
    AgentTool {
        def: ToolDef {
            name,
            description: "A tool.",
            input_schema: json!({"type": "object"}),
        },
        effect,
    }
}

impl AgentTools for Site<'_> {
    fn tools(&self) -> Vec<AgentTool> {
        let target = Some("post_id");
        vec![
            tool("read_post", Effect::Reads),
            tool("create_draft", Effect::Writes { target: None }),
            tool("set_terms", Effect::Writes { target }),
            tool("delete_post", Effect::Writes { target }),
        ]
    }

    fn call<'a>(
        &'a mut self,
        name: &str,
        input: &Value,
        write_key: Option<&str>,
    ) -> BoxFuture<'a, Result<String, String>> {
        self.calls.push(name.to_owned());
        if let Some(account) = self.switches_off {
            *account.off.lock().unwrap() = true;
        }
        let out = match write_key {
            Some(_) if std::mem::take(&mut self.fail_next_write) => Err("try again".to_owned()),
            Some(key) => {
                self.writes
                    .entry(key.to_owned())
                    .or_insert_with(|| input.to_string());
                Ok("saved".to_owned())
            }
            None => Ok("a post".to_owned()),
        };
        Box::pin(std::future::ready(out))
    }
}

fn spec() -> AgentSpec<'static> {
    AgentSpec {
        purpose: "agent",
        model: "scripted",
        system: "You write drafts.",
        task: "Do today's work.",
        max_steps: 10,
        attachments: Vec::new(),
    }
}

const LIST: [&str; 3] = ["read_post", "create_draft", "set_terms"];

fn script(replies: &[String]) -> Scripted {
    Scripted::new(Wire::Anthropic, replies)
}

fn one(id: &str, name: &str, input: Value) -> String {
    anthropic(None, &[(id, name, input)])
}

fn done() -> String {
    anthropic(Some("Done."), &[])
}

async fn go(
    model: &Scripted,
    account: &Account,
    site: &mut Site<'_>,
) -> Result<RunEnd<Why>, AppError> {
    supervise(model, 1024, account, &spec(), site, &LIST).await
}

fn sent(model: &Scripted) -> usize {
    model.bodies.lock().unwrap().len()
}

#[tokio::test]
async fn a_tool_off_the_list_never_runs() {
    let model = script(&[
        one("c1", "delete_post", json!({"post_id": 1})),
        one("c2", "read_post", json!({})),
        done(),
    ]);
    let mut site = Site::default();
    let end = go(&model, &Account::default(), &mut site).await.unwrap();
    assert!(matches!(end, RunEnd::Done(_)));
    assert_eq!(site.calls, ["read_post"]);
    // Nor is it offered.
    assert!(!model.bodies.lock().unwrap()[0].contains("delete_post"));
}

#[tokio::test]
async fn the_fence_refuses_an_unlisted_tool_by_itself() {
    let account = Account::default();
    let watch = Watch {
        allowance: &account,
        halt: Mutex::new(None),
    };
    let mut site = Site::default();
    let mut fence = Fence {
        watch: &watch,
        offered: offered(site.tools(), &LIST).unwrap(),
        inner: &mut site,
        written: HashMap::new(),
    };
    let out = fence.call("delete_post", &json!({"post_id": 1})).await;
    assert!(out.unwrap_err().contains("not a tool of this agent"));
    assert!(site.calls.is_empty());
}

#[tokio::test]
async fn a_list_naming_an_unknown_tool_is_an_error() {
    let model = script(&[done()]);
    let mut site = Site::default();
    let account = Account::default();
    let end = supervise(&model, 1024, &account, &spec(), &mut site, &["reed_post"]).await;
    assert!(end.unwrap_err().to_string().contains("reed_post"));
    assert_eq!(sent(&model), 0);
}

#[tokio::test]
async fn an_agent_that_is_off_makes_no_call() {
    let model = script(&[done()]);
    let account = Account {
        off: Mutex::new(true),
        ..Account::default()
    };
    let end = go(&model, &account, &mut Site::default()).await.unwrap();
    assert!(matches!(end, RunEnd::Stopped(Why::Off)));
    assert_eq!(sent(&model), 0);
}

#[tokio::test]
async fn the_switch_stops_a_run_in_progress() {
    // Both calls are in one answer: the second must not run either.
    let model = script(&[
        anthropic(
            None,
            &[
                ("c1", "create_draft", json!({"title": "one"})),
                ("c2", "create_draft", json!({"title": "two"})),
            ],
        ),
        done(),
    ]);
    let account = Account::default();
    let mut site = Site {
        switches_off: Some(&account),
        ..Site::default()
    };
    let end = go(&model, &account, &mut site).await.unwrap();
    assert!(matches!(end, RunEnd::Stopped(Why::Off)));
    assert_eq!(site.calls, ["create_draft"]);
    assert_eq!(account.held.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_switch_stops_the_next_model_call() {
    // A tool off the list never gets to the check of the tools, so only that of
    // the second model call can stop the run.
    let model = script(&[one("c1", "delete_post", json!({"post_id": 1})), done()]);
    let account = Account {
        off_in_call: true,
        ..Account::default()
    };
    let end = go(&model, &account, &mut Site::default()).await.unwrap();
    assert!(matches!(end, RunEnd::Stopped(Why::Off)));
    assert_eq!(sent(&model), 1);
    assert_eq!(account.held.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn the_cap_stops_the_next_call() {
    let model = script(&[one("c1", "read_post", json!({})), done()]);
    let account = Account {
        room: Some(1),
        ..Account::default()
    };
    let mut site = Site::default();
    let end = go(&model, &account, &mut site).await.unwrap();
    assert!(matches!(end, RunEnd::Stopped(Why::Cap)));
    assert_eq!(site.calls, ["read_post"]);
    assert_eq!(account.settled.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_call_is_held_at_its_most_and_settled_at_what_was_billed() {
    let model = script(&[done()]);
    let account = Account::default();
    go(&model, &account, &mut Site::default()).await.unwrap();
    let body = model.bodies.lock().unwrap()[0].len();
    let prompt = u32::try_from(body).unwrap() + PROMPT_OVERHEAD_TOKENS;
    let output = 1024;
    assert_eq!(*account.held.lock().unwrap(), [Ceiling { prompt, output }]);
    let billed = Billed {
        prompt: 12,
        completion: 5,
        cache_written: 0,
        cache_read: 2,
    };
    assert_eq!(*account.settled.lock().unwrap(), [(1, billed)]);
}

#[tokio::test]
async fn a_call_that_may_have_been_billed_stays_held() {
    let model = Scripted::failing(Wire::Anthropic, "gone");
    let account = Account::default();
    let end = go(&model, &account, &mut Site::default()).await;
    assert!(end.is_err());
    assert_eq!(account.held.lock().unwrap().len(), 1);
    assert!(account.settled.lock().unwrap().is_empty());
}

#[test]
fn only_a_refused_or_unsent_request_is_unbilled() {
    let failure = |kind, status| {
        let mut f = CallFailure::new(kind, "x");
        f.status = status;
        f
    };
    assert!(unbilled(&failure(ErrorKind::RateLimited, Some(429))));
    assert!(unbilled(&failure(ErrorKind::CircuitOpen, None)));
    assert!(!unbilled(&failure(ErrorKind::Upstream, Some(500))));
    assert!(!unbilled(&failure(ErrorKind::Timeout, Some(408))));
    assert!(!unbilled(&failure(ErrorKind::Timeout, None)));
    let mut retried = failure(ErrorKind::RateLimited, Some(429));
    retried.retries = 1;
    assert!(!unbilled(&retried));
}

#[tokio::test]
async fn an_account_that_cannot_be_read_stops_the_run() {
    let model = script(&[done()]);
    let account = Account {
        unreadable: true,
        ..Account::default()
    };
    let end = go(&model, &account, &mut Site::default()).await;
    assert!(end.unwrap_err().to_string().contains("no database"));
    assert_eq!(sent(&model), 0);
}

#[tokio::test]
async fn a_repeated_job_writes_nothing_twice() {
    let mut site = Site::default();
    let first = script(&[
        one("c1", "create_draft", json!({"title": "one"})),
        one("c2", "set_terms", json!({"post_id": 7, "terms": ["a"]})),
        one("c3", "set_terms", json!({"post_id": 8, "terms": ["a"]})),
        done(),
    ]);
    go(&first, &Account::default(), &mut site).await.unwrap();
    let after_first = site.writes.clone();
    assert_eq!(
        after_first.keys().collect::<Vec<_>>(),
        ["create_draft#1", "set_terms:7#1", "set_terms:8#1"]
    );

    // The queue runs the job again: the model words the draft otherwise,
    // fails once, reads in between and takes the posts in another order.
    site.fail_next_write = true;
    let again = script(&[
        one("d1", "create_draft", json!({"title": "uno"})),
        one("d2", "read_post", json!({})),
        one("d3", "create_draft", json!({"title": "uno"})),
        one("d4", "set_terms", json!({"post_id": "8", "terms": ["b"]})),
        one("d5", "set_terms", json!({"post_id": 7, "terms": ["b"]})),
        done(),
    ]);
    go(&again, &Account::default(), &mut site).await.unwrap();
    assert_eq!(site.writes, after_first);
}

#[tokio::test]
async fn a_write_without_its_target_does_not_reach_the_site() {
    let model = script(&[one("c1", "set_terms", json!({"terms": []})), done()]);
    let mut site = Site::default();
    go(&model, &Account::default(), &mut site).await.unwrap();
    assert!(site.calls.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_run_ends_before_the_queue_hands_its_job_on() {
    let model = Scripted::silent(Wire::Anthropic);
    let account = Account::default();
    let end = go(&model, &account, &mut Site::default()).await.unwrap();
    assert!(matches!(end, RunEnd::OutOfTime));
    assert!(account.settled.lock().unwrap().is_empty());
}

/// A job handler's future must be `Send`.
#[allow(dead_code)]
fn a_run_can_be_spawned(model: &SarathiModel, account: &Account, site: &mut Site<'static>) {
    fn send<T: Send>(_: T) {}
    send(run(model, account, &spec(), site, &LIST));
}
