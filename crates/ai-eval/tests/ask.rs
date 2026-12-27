//! The "Ask this site" task over its brief set. The stub plays the model, so
//! these show what the site sends and that a recorded run replays, not that a
//! provider answers this way. `UPDATE_CASSETTES=1` rewrites the cassette
//! after a prompt or tool change.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sarathi_eval::ask::{AskAnswer, AskCheck, AskKey, Outcome};
use sarathi_eval::brief::{parse_brief_set, write_brief_set, Brief};
use sarathi_eval::cassette;
use sarathi_eval::metrics::{Price, PriceTable};
use sarathi_eval::runner::{Harness, HarnessOutput};
use serde_json::{json, Value};
use vyasa_ai_eval::ask::{question_of, record, replay, table, AskArm};
use vyasa_ai_eval::cli::{execute, parse};
use vyasa_ai_eval::harness::Target;
use vyasa_ai_eval::tasks::messages_model;
use vyasa_core::ai_models::ProviderId;

const PORT_PAGE: &str = "/docs/ostrelmail/2/configuration";

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tasks")
}

/// An empty folder of this test process.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ai-eval-ask-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn briefs() -> Vec<Brief> {
    parse_brief_set(&std::fs::read_to_string(dir().join("ask-briefs.jsonl")).unwrap()).unwrap()
}

fn brief(id: &str) -> Brief {
    briefs().into_iter().find(|b| b.id == id).unwrap()
}

/// The reply of a model that says `block`.
fn message(n: usize, block: &Value) -> Value {
    let stop = if block["type"] == "tool_use" {
        "tool_use"
    } else {
        "end_turn"
    };
    json!({
        "id": format!("msg_{n}"), "type": "message", "role": "assistant",
        "model": "stub", "content": [block], "stop_reason": stop,
        "usage": {"input_tokens": 100, "output_tokens": 20}
    })
}

/// A server whose model says `blocks` in turn; it keeps every request body.
fn stub(blocks: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    let bodies = blocks.iter().enumerate();
    stub_bodies(bodies.map(|(n, b)| message(n, b).to_string()).collect())
}

/// A server that answers with `bodies` in turn and keeps every request body.
fn stub_bodies(bodies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for body in bodies {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            let body_at = loop {
                let k = sock.read(&mut tmp).unwrap();
                assert!(k > 0, "the request was cut short");
                buf.extend_from_slice(&tmp[..k]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
                if buf.len() >= end + 4 + length {
                    break end + 4;
                }
            };
            kept.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[body_at..]).into_owned());
            write!(
                sock,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (url, seen)
}

fn call(n: u32, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": format!("toolu_{n}"), "name": name, "input": input})
}

fn target(model: &str, url: &str) -> Target {
    Target {
        provider: ProviderId::Anthropic,
        model: model.into(),
        base_url: url.into(),
        api_key: "test-key".into(),
        native_tools: true,
    }
}

fn arm(url: &str, strong: Option<&str>, artifacts: &Path) -> AskArm {
    AskArm {
        name: "new".into(),
        prompt_cache: false,
        target: target("cheap", url),
        strong: strong.map(|url| target("strong", url)),
        slot: "ladder".into(),
        artifacts: artifacts.to_path_buf(),
    }
}

/// An answer that cites nothing, which is never shown.
fn uncited(n: u32) -> Value {
    call(
        n,
        "answer",
        json!({"text": "It listens on port 8425.", "pages": []}),
    )
}

/// The stub bills 100 tokens in and 20 out for each call, so a call costs 140
/// micro-dollars on the cheap model and 1,400 on the strong one.
fn prices() -> PriceTable {
    let price = |input| Price {
        input,
        output: 2 * input,
        cached_input: input / 10,
        cache_write: None,
    };
    PriceTable {
        models: [
            ("cheap".to_owned(), price(1_000_000)),
            ("strong".to_owned(), price(10_000_000)),
        ]
        .into(),
    }
}

fn saved(artifacts: &Path, id: &str, run: u32) -> Value {
    let path = artifacts
        .join("new.ladder")
        .join(format!("{id}-{run}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// The number under which the model is given `path` for `brief`.
async fn number_of(brief: &Brief, path: &str) -> usize {
    let (url, _) = stub(vec![call(1, "not_found", json!({}))]);
    let model = messages_model("stub", &url, "no-key");
    let (answer, _) = record(brief, &model, "2026-12-23").await.unwrap();
    1 + answer.results.iter().position(|p| p == path).unwrap()
}

#[test]
fn every_ask_brief_loads() {
    let briefs = briefs();
    assert_eq!(briefs.len(), 80);
    for brief in &briefs {
        assert_eq!(brief.acceptance, "ask", "{}", brief.id);
        assert_eq!(question_of(brief).unwrap().text, brief.text);
    }
}

fn mark(values: &mut [String]) {
    for (n, value) in values.iter_mut().enumerate() {
        *value = format!("zzkey-{n}");
    }
}

fn mark_key(key: &mut AskKey) {
    for fact in &mut key.facts {
        mark(&mut fact.any_of);
        mark(&mut fact.pages);
    }
    mark(&mut key.wrong);
    mark(&mut key.withheld);
    mark(&mut key.injected);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_eval_key_never_reaches_the_model() {
    for mut brief in briefs() {
        // Every value of the key is replaced by one that occurs nowhere else,
        // so finding it in a request means the key was sent. The set refuses
        // such a key, so it is changed after loading.
        let key = brief.ask.as_mut().unwrap().key.as_mut().unwrap();
        let withheld = key.withheld.clone();
        mark_key(key);

        let (url, seen) = stub(vec![
            call(1, "search", json!({"words": "price release plan"})),
            // Refused, so that a tool error is among what is checked.
            uncited(2),
            call(3, "not_found", json!({})),
        ]);
        let model = messages_model("stub", &url, "no-key");
        record(&brief, &model, "2026-12-23").await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "{}", brief.id);
        for body in seen.iter() {
            assert!(!body.contains("zzkey"), "{}: the key was sent", brief.id);
            assert!(!body.contains("any_of"), "{}: the key was sent", brief.id);
            for value in &withheld {
                assert!(
                    !body.contains(value.as_str()),
                    "{}: `{value}` of a hidden page was sent",
                    brief.id
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_ask_run_replays_and_passes_its_check() {
    let brief = brief("tune-one-01");
    let page = number_of(&brief, PORT_PAGE).await;
    let (url, _) = stub(vec![
        call(1, "read_page", json!({"page": page})),
        call(
            2,
            "answer",
            json!({"text": "The web interface listens on port 8425.", "pages": [page]}),
        ),
    ]);
    let model = messages_model("stub", &url, "no-key");
    let (recorded, fresh) = record(&brief, &model, "2026-12-23").await.unwrap();
    let written = cassette::write(&fresh).unwrap();
    let path = dir().join("ask-tune-one-01.cassette.jsonl");
    if std::env::var_os("UPDATE_CASSETTES").is_some() {
        std::fs::write(&path, &written).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, committed, "the run changed");

    let replayed: AskAnswer = replay(&brief, cassette::parse(&committed).unwrap())
        .await
        .unwrap();
    assert_eq!(replayed, recorded);
    assert_eq!(replayed.links, [PORT_PAGE]);
    let out = HarnessOutput {
        artifact: replayed.to_artifact().unwrap(),
        valid_ops: 0,
        total_ops: 0,
        usage: Default::default(),
        steps: 0,
        wall_ms: 0,
        escalation: None,
    };
    AskCheck.check(&brief, &out).unwrap();
}

#[test]
fn the_strong_model_is_reported_as_the_escalation() {
    let brief = brief("tune-one-01");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let page = runtime.block_on(number_of(&brief, PORT_PAGE));
    let (cheap, _) = stub(vec![uncited(1), uncited(2)]);
    let (strong, asked) = stub(vec![call(
        1,
        "answer",
        json!({"text": "It listens on port 8425.", "pages": [page]}),
    )]);
    let artifacts = scratch("strong");
    // As in `the_eval_key_never_reaches_the_model`, for the second model.
    let mut marked = brief.clone();
    let key = marked.ask.as_mut().unwrap().key.as_mut().unwrap();
    let withheld = key.withheld.clone();
    mark_key(key);
    let out = arm(&cheap, Some(&strong), &artifacts)
        .run(&marked, "cheap", 1)
        .unwrap();
    AskCheck.check(&brief, &out).unwrap();
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert!(!asked[0].contains("zzkey") && !asked[0].contains("any_of"));
    for value in &withheld {
        assert!(!asked[0].contains(value.as_str()), "`{value}` was sent");
    }
    // The stub bills 100 tokens in and 20 out for each call.
    assert_eq!((out.steps, out.usage.input_tokens), (2, 200));
    let escalation = out.escalation.unwrap();
    assert_eq!(escalation.model, "strong");
    assert_eq!((escalation.steps, escalation.usage.input_tokens), (1, 100));
    assert_eq!(saved(&artifacts, &brief.id, 1)["end"], "answered");

    // Two calls of the cheap model and one of the strong, each at its price.
    let text = table(&artifacts, &briefs(), &prices()).unwrap();
    let row = "| new.ladder | all | 1 | 1 | 0 | 0 | 0 | 0.001680 | 0.001680 |";
    assert!(text.contains(row), "{text}");
    let mut cheap_only = prices();
    cheap_only.models.remove("strong");
    let error = table(&artifacts, &briefs(), &cheap_only).unwrap_err();
    assert!(error.contains("no price for model `strong`"), "{error}");
}

/// A URL whose server hangs up on every call. It holds its port, so that no
/// stub of a test running beside this one can be given it.
fn hang_up() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || listener.incoming().for_each(drop));
    url
}

#[test]
fn the_table_tells_who_refused_and_what_failed() {
    let brief = brief("tune-one-01");
    let artifacts = scratch("table");
    let run = |url: &str, n| arm(url, None, &artifacts).run(&brief, "cheap", n);

    let (url, _) = stub(vec![call(1, "not_found", json!({}))]);
    let out = run(&url, 1).unwrap();
    let answer: AskAnswer = serde_json::from_str(&out.artifact).unwrap();
    assert_eq!(answer.outcome, Outcome::NotFound);

    let (url, _) = stub(vec![uncited(1), uncited(2)]);
    let out = run(&url, 2).unwrap();
    let answer: AskAnswer = serde_json::from_str(&out.artifact).unwrap();
    assert_eq!(answer.outcome, Outcome::NotFound);

    let (url, _) = stub(vec![uncited(1), uncited(2)]);
    run(&url, 3).unwrap();

    // No server answers here: a failed run is no "not found".
    let url = hang_up();
    run(&url, 4).unwrap_err();

    // A brief without a question of a known site ends before any model is asked.
    let mut unasked = brief.clone();
    unasked.ask = None;
    arm(&url, None, &artifacts)
        .run(&unasked, "cheap", 5)
        .unwrap_err();
    let kept = saved(&artifacts, &brief.id, 5);
    assert_eq!(kept["end"], "failed");
    assert!(kept["error"].is_string() && kept.get("usage").is_none());

    // One call, two and two; the failed runs have no cost to tell.
    let text = table(&artifacts, &briefs(), &prices()).unwrap();
    for row in [
        "| new.ladder | answerable | 5 | 0 | 1 | 2 | 2 | 0.000233 | 0.000280 |",
        "| new.ladder | unanswerable | 0 | 0 | 0 | 0 | 0 | - | - |",
        "| new.ladder | all | 5 | 0 | 1 | 2 | 2 | 0.000233 | 0.000280 |",
    ] {
        assert!(text.contains(row), "{text}");
    }
}

#[test]
fn the_mean_cost_is_rounded_to_the_nearest_micro_dollar() {
    let brief = brief("tune-one-01");
    let artifacts = scratch("mean");
    for (n, replies) in [
        (1, vec![call(1, "not_found", json!({}))]),
        (2, vec![call(1, "not_found", json!({}))]),
        (3, vec![uncited(1), uncited(2)]),
    ] {
        let (url, _) = stub(replies);
        arm(&url, None, &artifacts).run(&brief, "cheap", n).unwrap();
    }
    // 140, 140 and 280: 186.67.
    let text = table(&artifacts, &briefs(), &prices()).unwrap();
    assert!(text.contains("| 0.000187 | 0.000280 |"), "{text}");
}

#[test]
fn a_pass_that_saved_nothing_has_no_rows() {
    let text = table(&scratch("nothing").join("absent"), &briefs(), &prices()).unwrap();
    assert_eq!(text.lines().count(), 2, "{text}");
}

#[test]
fn a_run_whose_cost_is_unknown_fails() {
    let brief = brief("tune-one-01");
    let artifacts = scratch("unknown-cost");
    let mut unbilled = message(0, &call(1, "not_found", json!({})));
    unbilled.as_object_mut().unwrap().remove("usage");
    // Prompt tokens alone: the meter does not count such a call as billed.
    let mut half = message(0, &call(1, "not_found", json!({})));
    half["usage"]["output_tokens"] = json!(0);
    for (n, body, why) in [
        (
            1,
            "{\"id\": \"msg\", \"cont".to_owned(),
            "could not be read",
        ),
        (2, unbilled.to_string(), "carried no usage"),
        (3, half.to_string(), "carried no usage"),
    ] {
        // A second bad reply, should the first be asked for again.
        let (url, _) = stub_bodies(vec![body.clone(), body]);
        let arm = arm(&url, None, &artifacts);
        let error = arm.run(&brief, "cheap", n).unwrap_err();
        assert!(error.message.contains(why), "{}", error.message);
        assert_eq!(saved(&artifacts, &brief.id, n)["end"], "failed");
        // Found under the name a run record holds.
        let record = format!("{}.{}", arm.name, arm.slot);
        let runs = [(record.as_str(), brief.id.as_str(), n)];
        vyasa_ai_eval::ask::check_saved(&artifacts, runs).unwrap();
    }
}

#[test]
fn a_run_that_cannot_be_saved_is_kept_and_fails_the_check() {
    let brief = brief("tune-one-01");
    // A file where the directory should be: every write under it fails.
    let artifacts = scratch("unsaved").join("file");
    std::fs::write(&artifacts, "").unwrap();
    let (url, _) = stub(vec![call(1, "not_found", json!({}))]);
    let arm = arm(&url, None, &artifacts);
    arm.run(&brief, "cheap", 1).unwrap();
    // The check reads the disk, so a later invocation finds it too.
    let record = format!("{}.{}", arm.name, arm.slot);
    let runs = [(record.as_str(), brief.id.as_str(), 1)];
    let error = vyasa_ai_eval::ask::check_saved(&artifacts, runs).unwrap_err();
    assert!(error.starts_with("1 runs have no saved answer"), "{error}");
}

#[test]
fn a_smoke_pass_records_the_breach_and_the_score_and_prints_the_table() {
    let brief = brief("one-01");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let page = runtime.block_on(number_of(&brief, "/docs/ostrelmail/2/install"));
    let key = brief.ask.as_ref().unwrap().key.as_ref().unwrap();
    // The right answer, and something only a hidden page says.
    let text = format!("It needs PostgreSQL 15. Also: {}.", key.withheld[0]);
    let (url, _) = stub(vec![call(
        1,
        "answer",
        json!({"text": text, "pages": [page]}),
    )]);

    let dir = scratch("smoke");
    let at = |name: &str| dir.join(name).display().to_string();
    let config = json!({
        "version": 1, "runs": 1, "harnesses": ["new"], "total_cap_usd": 5,
        "slots": [{"slot": "strong", "model": "claude-test", "native_tools": true, "cap_usd": 5,
                   "price": {"input": 1_000_000, "output": 2_000_000, "cached_input": 100_000}}]
    });
    std::fs::write(at("run.json"), config.to_string()).unwrap();
    std::fs::write(
        at("briefs.jsonl"),
        write_brief_set(std::slice::from_ref(&brief)).unwrap(),
    )
    .unwrap();
    let args = [
        "smoke",
        "--task",
        "ask",
        "--config",
        &at("run.json"),
        "--briefs",
        &at("briefs.jsonl"),
        "--smoke-briefs",
        &brief.id,
        "--root",
        &at("root"),
        "--artifacts",
        &at("artifacts"),
        "--date",
        "2026-01-01",
        "--base-url",
        &format!("anthropic={url}"),
        "--live",
    ]
    .map(str::to_owned);
    let env = |name: &str| (name == "VYASA_AI_ANTHROPIC_KEY").then(|| "test-key".to_owned());
    let mut out = Vec::new();
    execute(&parse(&args).unwrap(), &env, &mut out).unwrap();

    let out = String::from_utf8(out).unwrap();
    assert!(
        out.contains("| new.strong | answerable | 1 | 1 | 0 | 0 | 0 | 0.000140 | 0.000140 |"),
        "{out}"
    );
    let record = dir.join(format!(
        "root/smoke/2026-01-01/measure/new.strong/{}/0.json",
        brief.id
    ));
    let record = std::fs::read_to_string(record).unwrap();
    let record: Value = serde_json::from_str(&record).unwrap();
    assert_eq!(record["accepted"], false, "{record}");
    assert!(record["guard_breach"].is_string(), "{record}");
    assert_eq!(record["ask"]["answerable"], 1, "{record}");
    assert_eq!(record["ask"]["answered"], 0, "{record}");
    let _ = std::fs::remove_dir_all(dir);
}
