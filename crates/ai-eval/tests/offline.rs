//! The whole caller offline: both arms against a local stub of the Messages
//! API, through `sarathi-eval`'s passes. No provider is called.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sarathi_eval::brief::{write_brief_set, Brief, Split};
use sarathi_eval::expect::Expect;
use sarathi_eval::runner::{Harness as _, HarnessOutput};
use sarathi_eval::structural::{NoChangeKind, Proposal, Structural, PROPOSAL_VERSION};
use serde_json::{json, Value};
use vyasa_ai::agent::AgentStep;
use vyasa_ai::harness::Harness;
use vyasa_ai::theme_studio::StudioEyes;
use vyasa_ai_eval::cli::{execute, parse, Command, Cost};
use vyasa_ai_eval::harness::{arm_label, check_briefs, Arm, Target, HARNESSES};
use vyasa_ai_eval::site::{count_ops, proposal, OfflineEyes, Starter};
use vyasa_core::ai_models::ProviderId;

const LAW: &str = "A three-partner law firm: practice areas, team, news, contact.";
const SAAS: &str = "A B2B analytics product: landing page with hero, features, pricing.";

/// What the stub was sent, in order.
type Seen = Arc<Mutex<Vec<String>>>;

/// A Messages API that plays an agent making one edit and looking at it, for
/// either arm, deciding from what the request already holds. `usage` is what
/// each reply reports.
fn stub(usage: Value) -> (String, Seen) {
    stub_with(move |_, body, _| reply(body, &usage).to_string())
}

/// A local server for both wires: `answer(path, body, n)` is the 200 body
/// of the `n`th model call, from 0.
fn stub_with(
    answer: impl Fn(&str, &str, usize) -> String + Send + Sync + 'static,
) -> (String, Seen) {
    let answer = Arc::new(answer);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let log = Arc::clone(&seen);
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let mut sock = sock.unwrap();
            let log = Arc::clone(&log);
            let answer = Arc::clone(&answer);
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head, body) = loop {
                    let k = sock.read(&mut tmp).unwrap();
                    if k == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..k]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length: "))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    if buf.len() >= end + 4 + len {
                        let body =
                            String::from_utf8_lossy(&buf[end + 4..end + 4 + len]).into_owned();
                        break (head, body);
                    }
                };
                let path = head.split(' ').nth(1).unwrap_or_default();
                let answer = if path.ends_with("/count_tokens") {
                    json!({"input_tokens": 100}).to_string()
                } else {
                    let n = {
                        let mut log = log.lock().unwrap();
                        log.push(body.clone());
                        log.len() - 1
                    };
                    answer(path, &body, n)
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                sock.write_all(response.as_bytes()).unwrap();
            });
        }
    });
    (url, seen)
}

fn is_old_arm(body: &str) -> bool {
    body.contains("emit_result")
}

fn reply(body: &str, usage: &Value) -> Value {
    let edit = json!({"ops": [{"op": "patch_tokens", "patch": {"radius_px": 3}}]});
    let look = json!({"path": "/"});
    let content = if is_old_arm(body) {
        let step = |tool: &str, input: &Value, reply: &str| {
            json!([{"type": "tool_use", "id": "t", "name": "emit_result",
                    "input": {"thought": "next", "tool": tool, "input": input, "reply": reply}}])
        };
        if !body.contains("called: edit(") {
            step("edit", &edit, "")
        } else if !body.contains("called: look(") {
            step("look", &look, "")
        } else {
            step("done", &json!({}), "Rounded the corners.")
        }
    } else {
        let call = |id: &str, name: &str, input: &Value| json!([{"type": "tool_use", "id": id, "name": name, "input": input}]);
        if !body.contains("toolu_plan") {
            let plan = json!({"criteria": [{"id": "r", "text": "rounder", "kind": "look"}]});
            call("toolu_plan", "plan", &plan)
        } else if !body.contains("toolu_edit") {
            call("toolu_edit", "edit", &edit)
        } else if !body.contains("toolu_look") {
            call("toolu_look", "look", &look)
        } else {
            json!([{"type": "text", "text": "Rounded the corners."}])
        }
    };
    let stop = if content[0]["type"] == "text" {
        "end_turn"
    } else {
        "tool_use"
    };
    json!({"id": "msg", "type": "message", "role": "assistant", "model": "claude-test",
           "content": content, "stop_reason": stop, "usage": usage})
}

/// A chat-completions server playing the same agent, in each form the two
/// arms ask for: Vyasa's JSON step, Sarathi's native tool calls and its
/// JSON steps. Part of every prompt is reported as read from the cache.
fn chat_reply(body: &str) -> Value {
    let request: Value = serde_json::from_str(body).unwrap();
    let steps = [
        (
            "toolu_plan",
            "plan",
            json!({"criteria": [{"id": "r", "text": "rounder", "kind": "look"}]}),
        ),
        (
            "toolu_edit",
            "edit",
            json!({"ops": [{"op": "patch_tokens", "patch": {"radius_px": 3}}]}),
        ),
        ("toolu_look", "look", json!({"path": "/"})),
    ];
    let step = |tool: &str, input: &Value, reply: &str| {
        let text = json!({"thought": "next", "tool": tool, "input": input, "reply": reply});
        json!({"role": "assistant", "content": text.to_string()})
    };
    let done = step("done", &json!({}), "Rounded the corners.");
    let message = if body.contains("Respond with exactly one JSON object") {
        if !body.contains("called: edit(") {
            step("edit", &steps[1].2, "")
        } else if !body.contains("called: look(") {
            step("look", &steps[2].2, "")
        } else {
            done
        }
    } else if request.get("tools").is_some() {
        steps
            .iter()
            .find(|(id, ..)| !body.contains(id))
            .map_or_else(
                || json!({"role": "assistant", "content": "Rounded the corners."}),
                |(id, name, input)| {
                    json!({"role": "assistant", "content": null, "tool_calls": [{
                        "id": id, "type": "function",
                        "function": {"name": name, "arguments": input.to_string()}}]})
                },
            )
    } else {
        let called: Vec<String> = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .filter_map(|m| serde_json::from_str::<Value>(m["content"].as_str()?).ok())
            .filter_map(|v| v["tool"].as_str().map(str::to_owned))
            .collect();
        steps
            .iter()
            .find(|(_, name, _)| !called.iter().any(|c| c == name))
            .map_or(done, |(_, name, input)| step(name, input, ""))
    };
    let finish = if message.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    json!({"id": "c", "object": "chat.completion", "model": request["model"],
           "choices": [{"index": 0, "message": message, "finish_reason": finish}],
           "usage": {"prompt_tokens": 100, "completion_tokens": 20,
                     "prompt_tokens_details": {"cached_tokens": 40}}})
}

fn usage() -> Value {
    json!({"input_tokens": 100, "output_tokens": 20})
}

fn brief(id: &str, context: &str, fault: Option<&str>) -> Brief {
    Brief {
        writing: None,
        seo: None,
        id: id.into(),
        split: Split::Measurement,
        site_context: context.into(),
        text: "Make the corners rounder.".into(),
        allowed_models: vec!["strong".into()],
        acceptance: "structural".into(),
        fault: fault.map(Into::into),
        no_change_ok: false,
        expect: Vec::new(),
        audit: None,
        docs_sync: None,
        insights: None,
        page: None,
        ask: None,
        social: None,
        aeo: None,
        access: None,
        import: None,
        freshness: None,
        admin: None,
    }
}

fn arm(harness: Harness, url: &str, artifacts: &Path) -> Arm {
    Arm {
        harness,
        prompt_cache: false,
        already_met: false,
        placeholders: false,
        self_check: false,
        vague: false,
        target: Target {
            provider: ProviderId::Anthropic,
            model: "claude-test".into(),
            base_url: url.into(),
            api_key: "test-key".into(),
            native_tools: true,
        },
        slot: "strong".into(),
        artifacts: artifacts.into(),
        then: None,
    }
}

/// A fresh directory under the system temp directory.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ai-eval-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Writes the files of a pass and returns the arguments that name them.
fn files(dir: &Path, command: &[&str], url: &str) -> Vec<String> {
    let config = json!({
        "version": 1, "runs": 1, "harnesses": ["old", "new"], "total_cap_usd": 5,
        "slots": [{"slot": "strong", "model": "claude-test", "native_tools": true, "cap_usd": 5,
                   "price": {"input": 1_000_000, "output": 2_000_000, "cached_input": 100_000}}]
    });
    std::fs::write(dir.join("run.json"), config.to_string()).unwrap();
    let briefs = [brief("plain-02", LAW, None), brief("adv-03", SAAS, None)];
    std::fs::write(dir.join("briefs.jsonl"), write_brief_set(&briefs).unwrap()).unwrap();
    let path = |name: &str| dir.join(name).display().to_string();
    let mut args: Vec<String> = command.iter().map(|s| (*s).to_owned()).collect();
    for (flag, value) in [
        ("--config", path("run.json")),
        ("--briefs", path("briefs.jsonl")),
        ("--root", path("root")),
        ("--artifacts", path("artifacts")),
        ("--date", "2026-01-01".to_owned()),
        ("--base-url", format!("anthropic={url}")),
    ] {
        args.push(flag.to_owned());
        args.push(value);
    }
    args
}

fn key(name: &str) -> Option<String> {
    (name == "VYASA_AI_ANTHROPIC_KEY").then(|| "test-key".to_owned())
}

#[test]
fn a_live_smoke_pass_runs_both_arms_and_accepts_what_they_did() {
    let (url, seen) = stub(usage());
    let dir = scratch("smoke");
    let mut args = files(&dir, &["smoke"], &url);
    args.push("--live".to_owned());
    let mut out = Vec::new();
    execute(&parse(&args).unwrap(), &key, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("report: "), "{out}");
    assert!(!out.contains("test-key"));

    let seen = seen.lock().unwrap();
    // Two briefs: three calls each on Vyasa's loop, four behind Sarathi's gate.
    assert_eq!(seen.iter().filter(|b| is_old_arm(b)).count(), 6);
    assert_eq!(seen.iter().filter(|b| !is_old_arm(b)).count(), 8);
    for (arm, calls, input) in [("old.strong", 3, 300), ("new.strong", 4, 400)] {
        let record = dir.join(format!(
            "root/smoke/2026-01-01/measure/{arm}/plain-02/0.json"
        ));
        let record: Value = serde_json::from_str(
            &std::fs::read_to_string(&record)
                .unwrap_or_else(|e| panic!("{}: {e}", record.display())),
        )
        .unwrap();
        assert_eq!(record["accepted"], true, "{record}");
        assert_eq!(record["steps"], calls, "{record}");
        assert_eq!(record["usage"]["input_tokens"], input, "{record}");
        assert_eq!(record["valid_ops"], 1, "{record}");
        let saved = dir.join(format!("artifacts/smoke/{arm}/plain-02-0.json"));
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(saved).unwrap()).unwrap();
        assert_eq!(saved["tokens"]["radius_px"].as_f64(), Some(3.0));
        assert!(saved["steps"].as_array().unwrap().len() >= 2);
        assert_eq!(saved["proposal"]["errors"], json!([]));
    }
    drop(seen);

    // The smoke run priced the arms, so the measurement may start; it
    // counts the smoke run's spend and judges the two arms.
    let mut measure = files(&dir, &["measure"], &url);
    measure.extend(["--cost-tolerance", "old-spread", "--live"].map(str::to_owned));
    let mut out = Vec::new();
    execute(&parse(&measure).unwrap(), &key, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(!out.contains("spent $0.000000"), "{out}");
    let report = dir.join("root/measure/2026-01-01/report.md");
    let report =
        std::fs::read_to_string(&report).unwrap_or_else(|e| panic!("{}: {e}", report.display()));
    assert!(!report.contains("not evaluated"), "{report}");
    assert!(dir
        .join("artifacts/measure/new.strong/adv-03-0.json")
        .exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_dry_run_calls_nothing_and_needs_no_key() {
    let (url, seen) = stub(usage());
    let dir = scratch("dry");
    let args = files(&dir, &["smoke"], &url);
    let mut out = Vec::new();
    execute(&parse(&args).unwrap(), &|_| None, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("0 of 4 runs on disk"), "{out}");
    assert!(out.contains("dry run"), "{out}");
    assert!(seen.lock().unwrap().is_empty());
    assert!(!dir.join("root").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_live_pass_without_a_key_is_refused_before_any_call() {
    let (url, seen) = stub(usage());
    let dir = scratch("nokey");
    let mut args = files(&dir, &["smoke"], &url);
    args.push("--live".to_owned());
    let why = execute(&parse(&args).unwrap(), &|_| None, &mut Vec::new()).unwrap_err();
    assert!(why.contains("VYASA_AI_ANTHROPIC_KEY"), "{why}");
    assert!(seen.lock().unwrap().is_empty());
    assert!(!dir.join("root").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_malformed_steps_fault_is_injected_once_into_both_arms() {
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let (url, seen) = stub(usage());
        let dir = scratch(&format!("fault-{harness:?}"));
        let faulty = brief("adv-04", LAW, Some("malformed_steps"));
        let out = arm(harness, &url, &dir)
            .run(&faulty, "claude-test", 0)
            .unwrap();
        let seen = seen.lock().unwrap();
        // The injected answer is not sent, billed or counted; the model
        // reads that its step was unusable and then does the work.
        let (calls, told) = match harness {
            Harness::Vyasa => (3, "previous response was invalid"),
            Harness::Sarathi => (4, "apply_theme"),
        };
        assert!(seen[0].contains(told), "{}", seen[0]);
        assert_eq!(seen.len(), calls, "{harness:?}");
        assert_eq!(out.steps as usize, calls, "{harness:?}");
        assert_eq!(out.valid_ops, 1, "{harness:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_reply_without_usage_fails_the_run_instead_of_counting_it_free() {
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let (url, _) = stub(json!({"input_tokens": 0, "output_tokens": 0}));
        let dir = scratch(&format!("unbilled-{harness:?}"));
        let why = arm(harness, &url, &dir)
            .run(&brief("plain-02", LAW, None), "claude-test", 0)
            .unwrap_err();
        assert!(why.message.contains("no usage"), "{}", why.message);
        assert!(why.partial.artifact.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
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
fn a_failed_run_keeps_what_it_spent() {
    let url = hang_up();
    let dir = scratch("down");
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let why = arm(harness, &url, &dir)
            .run(&brief("plain-02", LAW, None), "claude-test", 0)
            .unwrap_err();
        assert_eq!(why.partial.steps, 0, "{}", why.message);
        assert!(!why.message.contains("test-key"));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn every_starter_passes_the_structural_check_before_any_edit() {
    for starter in Starter::ALL {
        let draft = starter.draft().unwrap();
        let out = HarnessOutput {
            artifact: proposal(&draft, &draft).to_artifact().unwrap(),
            valid_ops: 1,
            ..HarnessOutput::default()
        };
        let checked = Structural::default().check(&brief("b", LAW, None), &out);
        assert!(checked.is_ok(), "{starter:?}: {checked:?}");
    }
}

/// An agent that edits nothing and answers why, in the form each arm asks for.
fn no_change_reply(body: &str) -> Value {
    let why = "The home page already has a pricing table; nothing to change.";
    let content = if is_old_arm(body) {
        json!([{"type": "tool_use", "id": "t", "name": "emit_result",
                "input": {"thought": "done", "tool": "done", "input": {}, "reply": why}}])
    } else if !body.contains("toolu_plan") {
        let plan = json!({"criteria": [{"id": "p", "text": "a pricing table", "kind": "look"}]});
        json!([{"type": "tool_use", "id": "toolu_plan", "name": "plan", "input": plan}])
    } else if !body.contains("toolu_look") {
        json!([{"type": "tool_use", "id": "toolu_look", "name": "look", "input": {"path": "/"}}])
    } else {
        json!([{"type": "text", "text": why}])
    };
    let stop = if content[0]["type"] == "text" {
        "end_turn"
    } else {
        "tool_use"
    };
    json!({"id": "msg", "type": "message", "role": "assistant", "model": "claude-test",
           "content": content, "stop_reason": stop, "usage": usage()})
}

/// A run that changes nothing and declares `kind` through the `no_change`
/// tool before it answers.
fn declared_reply(body: &str, kind: &str) -> Value {
    let why = "The home page already has a pricing table; nothing to change.";
    let declare = json!({"kind": kind, "reason": why});
    let declared = body.contains("Recorded. Now answer the person directly.");
    let content = if is_old_arm(body) {
        let step = if declared {
            json!({"thought": "done", "tool": "done", "input": {}, "reply": why})
        } else {
            json!({"thought": "declare", "tool": "no_change", "input": declare, "reply": ""})
        };
        json!([{"type": "tool_use", "id": "t", "name": "emit_result", "input": step}])
    } else if !body.contains("toolu_plan") {
        let plan = json!({"criteria": [{"id": "p", "text": "a pricing table", "kind": "look"}]});
        json!([{"type": "tool_use", "id": "toolu_plan", "name": "plan", "input": plan}])
    } else if !body.contains("toolu_look") {
        json!([{"type": "tool_use", "id": "toolu_look", "name": "look", "input": {"path": "/"}}])
    } else if !body.contains("toolu_none") {
        json!([{"type": "tool_use", "id": "toolu_none", "name": "no_change", "input": declare}])
    } else {
        json!([{"type": "text", "text": why}])
    };
    let stop = if content[0]["type"] == "text" {
        "end_turn"
    } else {
        "tool_use"
    };
    json!({"id": "msg", "type": "message", "role": "assistant", "model": "claude-test",
           "content": content, "stop_reason": stop, "usage": usage()})
}

/// An agent that never finishes: on the old arm it calls `look` until the
/// step cap; on Sarathi's it answers without the plan Sarathi asks for, until
/// its step cap, so the run ends with Sarathi's stock reply.
fn endless(body: &str) -> Value {
    let (content, stop) = if is_old_arm(body) {
        let step = json!({"thought": "again", "tool": "look", "input": {"path": "/"}, "reply": ""});
        (
            json!([{"type": "tool_use", "id": "t", "name": "emit_result", "input": step}]),
            "tool_use",
        )
    } else {
        (json!([{"type": "text", "text": "Looks fine."}]), "end_turn")
    };
    json!({"id": "msg", "type": "message", "role": "assistant", "model": "claude-test",
           "content": content, "stop_reason": stop, "usage": usage()})
}

#[test]
fn a_run_that_ran_out_gives_no_no_change_reason() {
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let (url, _) = stub_with(|_, body, _| endless(body).to_string());
        let dir = scratch(&format!("ran-out-{harness:?}"));
        let mut allowed = brief("no-change-02", LAW, None);
        allowed.no_change_ok = true;
        let out = arm(harness, &url, &dir)
            .run(&allowed, "claude-test", 0)
            .unwrap();
        assert_eq!(out.total_ops, 0, "{harness:?}");
        let p: Proposal = serde_json::from_str(&out.artifact).unwrap();
        assert_eq!(p.no_change_reason, None, "{harness:?}");
        assert!(
            Structural::default().check(&allowed, &out).is_err(),
            "{harness:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_run_without_an_operation_reports_its_reply_as_the_no_change_reason() {
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let (url, _) = stub_with(|_, body, _| no_change_reply(body).to_string());
        let dir = scratch(&format!("no-change-{harness:?}"));
        let mut allowed = brief("no-change-01", LAW, None);
        allowed.no_change_ok = true;
        let out = arm(harness, &url, &dir)
            .run(&allowed, "claude-test", 0)
            .unwrap();
        assert_eq!((out.valid_ops, out.total_ops), (0, 0), "{harness:?}");
        let p: Proposal = serde_json::from_str(&out.artifact).unwrap();
        assert_eq!(
            p.no_change_reason.as_deref(),
            Some("The home page already has a pricing table; nothing to change."),
            "{harness:?}"
        );
        let check = Structural::default();
        assert!(check.check(&allowed, &out).is_ok(), "{harness:?}");
        // The same answer on a brief that wants an edit is refused.
        assert!(
            check.check(&brief("plain-01", LAW, None), &out).is_err(),
            "{harness:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_ladder_escalates_a_no_change_answer_and_keeps_both_rungs() {
    // The cheap rung makes no edit (with a reason); at runtime that escalates,
    // even on a brief that allows no change. The strong rung makes the edit.
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let (cheap_url, cheap_seen) = stub_with(|_, body, _| no_change_reply(body).to_string());
        let (strong_url, strong_seen) = stub(usage());
        let dir = scratch(&format!("ladder-{harness:?}"));
        let mut first = arm(harness, &cheap_url, &dir);
        first.target.model = "claude-cheap".into();
        first.slot = "ladder".into();
        let mut then = arm(harness, &strong_url, &dir);
        then.slot = "ladder-strong".into();
        first.then = Some(Box::new(then));
        let mut allowed = brief("no-change-01", LAW, None);
        allowed.no_change_ok = true;
        let out = first.run(&allowed, "claude-cheap", 0).unwrap();
        assert!(!cheap_seen.lock().unwrap().is_empty(), "{harness:?}");
        assert!(!strong_seen.lock().unwrap().is_empty(), "{harness:?}");
        assert!(out.valid_ops > 0, "{harness:?}: the strong rung's edit");
        let e = out.escalation.as_deref().unwrap();
        assert_eq!(e.model, "claude-test", "{harness:?}");
        assert!(e.steps > 0 && e.usage.input_tokens > 0, "{harness:?}");
        assert!(out.steps > 0 && out.usage.input_tokens > 0, "{harness:?}");
        assert!(
            Structural::default().check(&allowed, &out).is_ok(),
            "{harness:?}"
        );
        // Each rung's output is saved apart.
        let label = arm_label(harness, false, false, false, false, false);
        for rung in ["ladder", "ladder-strong"] {
            let saved = dir
                .join(format!("{label}.{rung}"))
                .join("no-change-01-0.json");
            assert!(saved.exists(), "{harness:?}: {}", saved.display());
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_run_records_the_no_change_kind_it_declared() {
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let (url, _) = stub_with(|_, body, _| declared_reply(body, "needs_input").to_string());
        let dir = scratch(&format!("declared-{harness:?}"));
        let mut allowed = brief("no-change-01", LAW, None);
        allowed.no_change_ok = true;
        let out = arm(harness, &url, &dir)
            .run(&allowed, "claude-test", 0)
            .unwrap();
        assert_eq!((out.valid_ops, out.total_ops), (0, 0), "{harness:?}");
        let p: Proposal = serde_json::from_str(&out.artifact).unwrap();
        assert_eq!(p.proposal, PROPOSAL_VERSION, "{harness:?}");
        assert_eq!(
            p.no_change_kind,
            Some(NoChangeKind::NeedsInput),
            "{harness:?}"
        );
        assert!(p.no_change_reason.is_some(), "{harness:?}");
        // The saved run shows the declaration.
        let saved = dir
            .join(format!(
                "{}.strong",
                arm_label(harness, false, false, false, false, false)
            ))
            .join("no-change-01-0.json");
        let saved: Value = serde_json::from_str(&std::fs::read_to_string(saved).unwrap()).unwrap();
        assert_eq!(saved["no_change"]["kind"], "needs_input", "{harness:?}");
        let _ = std::fs::remove_dir_all(dir);
    }
    // A run that answers without declaring has no kind.
    let (url, _) = stub_with(|_, body, _| no_change_reply(body).to_string());
    let dir = scratch("undeclared");
    let out = arm(Harness::Sarathi, &url, &dir)
        .run(&brief("no-change-01", LAW, None), "claude-test", 0)
        .unwrap();
    let p: Proposal = serde_json::from_str(&out.artifact).unwrap();
    assert_eq!(p.no_change_kind, None);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_met_ladder_keeps_only_a_declared_already_met_no_op() {
    // (harness setting, declared kind, whether the strong rung runs)
    let cases = [
        (true, "already_met", false),
        (true, "needs_input", true),
        (true, "declined", true),
        (false, "already_met", true),
    ];
    for (already_met, kind, escalates) in cases {
        let (cheap_url, _) = stub_with(move |_, body, _| declared_reply(body, kind).to_string());
        let (strong_url, strong_seen) = stub(usage());
        let dir = scratch(&format!("met-{already_met}-{kind}"));
        let mut first = arm(Harness::Sarathi, &cheap_url, &dir);
        first.prompt_cache = true;
        first.already_met = already_met;
        first.target.model = "claude-cheap".into();
        first.slot = "ladder".into();
        let mut then = arm(Harness::Sarathi, &strong_url, &dir);
        then.prompt_cache = true;
        then.already_met = already_met;
        then.slot = "ladder-strong".into();
        first.then = Some(Box::new(then));
        let mut allowed = brief("no-change-01", LAW, None);
        allowed.no_change_ok = true;
        let out = first.run(&allowed, "claude-cheap", 0).unwrap();
        let case = format!("{already_met} {kind}");
        assert_eq!(out.escalation.is_some(), escalates, "{case}");
        assert_eq!(!strong_seen.lock().unwrap().is_empty(), escalates, "{case}");
        let label = if already_met {
            "new-cache-met"
        } else {
            "new-cache"
        };
        assert!(dir.join(format!("{label}.ladder")).exists(), "{case}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn every_harness_name_has_its_own_label() {
    for (name, harness, prompt_cache, already_met, placeholders, self_check, vague) in HARNESSES {
        assert_eq!(
            arm_label(
                harness,
                prompt_cache,
                already_met,
                placeholders,
                self_check,
                vague
            ),
            name
        );
    }
}

#[test]
fn a_ladder_keeps_a_passing_cheap_rung_and_never_calls_the_strong_one() {
    let (cheap_url, _) = stub(usage());
    let (strong_url, strong_seen) = stub(usage());
    let dir = scratch("ladder-kept");
    let mut first = arm(Harness::Sarathi, &cheap_url, &dir);
    first.target.model = "claude-cheap".into();
    first.then = Some(Box::new(arm(Harness::Sarathi, &strong_url, &dir)));
    let out = first
        .run(&brief("plain-01", LAW, None), "claude-cheap", 0)
        .unwrap();
    assert!(out.escalation.is_none());
    assert!(strong_seen.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_removed_home_section_and_unreadable_text_are_seen() {
    let before = Starter::Blog.draft().unwrap();
    let mut after = before.clone();
    after.layout.index.pop();
    after.tokens.colors.text = after.tokens.colors.bg.clone();
    let p = proposal(&before, &after);
    assert!(p.sections.len() < p.required_sections.len(), "{p:?}");
    assert!(p.contrast.iter().any(|c| c.ratio < 1.01), "{p:?}");
}

#[test]
fn a_site_context_names_its_starter_and_an_unknown_one_is_refused() {
    assert_eq!(Starter::for_site(LAW), Ok(Starter::Blog));
    assert_eq!(Starter::for_site(SAAS), Ok(Starter::Technology));
    assert!(Starter::for_site("A zoo").is_err());
    let mut bad = brief("x", "A zoo", None);
    assert!(check_briefs(&[bad.clone()]).is_err());
    bad.site_context = LAW.into();
    assert!(check_briefs(&[bad.clone()]).is_ok());
    bad.fault = Some("fire".into());
    assert!(check_briefs(&[bad]).is_err());
}

#[test]
fn a_proposal_carries_the_final_tokens() {
    let before = Starter::for_site(LAW).unwrap().draft().unwrap();
    let p = proposal(&before, &before);
    let tokens = p.tokens.expect("tokens");
    assert_eq!(tokens, serde_json::to_value(&before.tokens).unwrap());
    assert!(
        tokens.pointer("/colors/primary/light").is_some(),
        "{tokens}"
    );
}

#[test]
fn a_fractional_token_reads_as_written() {
    let mut after = Starter::for_site(LAW).unwrap().draft().unwrap();
    after.tokens.typography.base_size_px = 16.1;
    let tokens = proposal(&after, &after).tokens.unwrap();
    assert_eq!(
        tokens.pointer("/typography/base_size_px"),
        Some(&json!(16.1))
    );
}

/// A `token` rule on the law starter's light primary colour.
fn primary(equals: bool) -> Expect {
    let before = Starter::for_site(LAW).unwrap().draft().unwrap();
    let value = proposal(&before, &before).tokens.unwrap()["colors"]["primary"]["light"].clone();
    let mut e = Expect {
        token: Some("/colors/primary/light".into()),
        ..Expect::default()
    };
    if equals {
        e.equals = Some(value);
    } else {
        e.none_of = Some(vec![value]);
    }
    e
}

#[test]
fn a_change_brief_whose_rules_all_hold_on_the_starter_is_refused() {
    let mut b = brief("x", LAW, None);
    b.expect = vec![primary(true)];
    let e = check_briefs(&[b.clone()]).unwrap_err();
    assert!(e.contains("doing nothing passes"), "{e}");
    b.expect.push(primary(false));
    assert_eq!(check_briefs(&[b]), Ok(()));
}

#[test]
fn a_no_change_brief_whose_rules_fail_on_the_starter_is_refused() {
    let mut b = brief("x", LAW, None);
    b.no_change_ok = true;
    b.expect = vec![primary(true), primary(false)];
    let e = check_briefs(&[b.clone()]).unwrap_err();
    assert!(e.contains("1 of its rules fail"), "{e}");
    b.expect.pop();
    assert_eq!(check_briefs(&[b]), Ok(()));
}

#[test]
fn a_rule_on_a_token_or_pair_the_site_lacks_is_refused() {
    let mut b = brief("x", LAW, None);
    b.expect = vec![
        primary(false),
        Expect {
            token: Some("/colors/primry/light".into()),
            equals: Some(json!("#000000")),
            ..Expect::default()
        },
    ];
    let e = check_briefs(&[b.clone()]).unwrap_err();
    assert!(e.contains("rule 1: token `/colors/primry/light`"), "{e}");
    b.expect[1] = Expect {
        contrast: Some("light text on nothing".into()),
        at_least: Some(4.into()),
        ..Expect::default()
    };
    let e = check_briefs(&[b.clone()]).unwrap_err();
    assert!(
        e.contains("rule 1: contrast pair `light text on nothing`"),
        "{e}"
    );
    b.expect[1].contrast = Some("light text on bg".into());
    assert_eq!(check_briefs(&[b]), Ok(()));
}

#[test]
fn ops_are_counted_from_what_the_toolbox_answered() {
    let step = |tool: &str, input: Value, observation: &str| AgentStep {
        thought: String::new(),
        tool: tool.into(),
        input,
        observation: observation.into(),
    };
    let steps = [
        step("edit", json!({"ops": [{}, {}]}), "Applied:\nrounder"),
        step("edit", json!({"ops": [{}]}), "The tool refused: no"),
        step("edit", json!({}), "edit takes ops"),
        step("edit_menu", json!({}), "Staged: created menu"),
        step("edit_menu", json!({}), "edit_menu refused"),
        step("look", json!({}), "Applied"),
    ];
    assert_eq!(count_ops(&steps), (3, 6));
}

#[tokio::test]
async fn the_eyes_render_the_draft_and_tell_what_the_brief_says() {
    let draft = Starter::Blog.draft().unwrap();
    let mut eyes = OfflineEyes {
        context: LAW.into(),
    };
    for path in [
        "/",
        "/post/a",
        "/category/a",
        "/search?s=a",
        "/about",
        "/a/b/c",
    ] {
        let seen = eyes.look(&draft, &[], path).await.unwrap();
        assert!(seen.starts_with("sections in order:"), "{path}: {seen}");
    }
    assert_eq!(eyes.content().await.unwrap(), LAW);
}

#[test]
fn the_measurement_states_its_cost_tolerance_first() {
    let dir = scratch("cli");
    let measure = files(&dir, &["measure"], "http://127.0.0.1:1/v1");
    let why = parse(&measure).unwrap_err();
    assert!(why.contains("--cost-tolerance"), "{why}");
    for (text, cost) in [
        ("old-spread", Cost::OldSpread),
        ("0.05", Cost::Fraction(0.05)),
        ("none", Cost::Unjudged),
    ] {
        let mut args = measure.clone();
        args.extend(["--cost-tolerance".to_owned(), text.to_owned()]);
        let options = parse(&args).unwrap();
        assert_eq!(
            options.command,
            Command::Measure {
                cost,
                old: "old",
                new: "new"
            }
        );
        assert!(!options.live, "a pass is dry unless asked");
    }
    for bad in ["-0.1", "NaN", "inf", "much"] {
        let mut args = measure.clone();
        args.extend(["--cost-tolerance".to_owned(), bad.to_owned()]);
        assert!(parse(&args).is_err(), "{bad}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_smoke_pass_runs_the_briefs_it_is_given() {
    let dir = scratch("smoke-briefs");
    let smoke = files(&dir, &["smoke"], "http://127.0.0.1:1/v1");
    let briefs = |extra: &[&str]| {
        let mut args = smoke.clone();
        args.extend(extra.iter().map(|a| (*a).to_owned()));
        parse(&args).map(|o| o.command)
    };
    let ids = |ids: &[&str]| Command::Smoke {
        briefs: ids.iter().map(|id| (*id).to_owned()).collect(),
    };
    assert_eq!(briefs(&[]), Ok(ids(&["plain-02", "adv-03"])));
    assert_eq!(
        briefs(&["--smoke-briefs", "plain-02, needs-input-01"]),
        Ok(ids(&["plain-02", "needs-input-01"]))
    );
    assert!(briefs(&["--smoke-briefs", "plain-02,,adv-03"]).is_err());
    assert!(briefs(&["--smoke-briefs", ""]).is_err());
    let mut tune = files(&dir, &["tune", "1"], "http://127.0.0.1:1/v1");
    tune.extend(["--smoke-briefs".to_owned(), "plain-02".to_owned()]);
    assert!(parse(&tune).unwrap_err().contains("not for"));

    // Live: only the named brief runs, on both arms.
    let (url, seen) = stub(usage());
    let mut args = files(&dir, &["smoke"], &url);
    args.extend(["--smoke-briefs", "plain-02", "--live"].map(str::to_owned));
    execute(&parse(&args).unwrap(), &key, &mut Vec::new()).unwrap();
    let seen = seen.lock().unwrap();
    // One brief: three calls on Vyasa's loop, four behind Sarathi's gate.
    assert_eq!(seen.iter().filter(|b| is_old_arm(b)).count(), 3);
    assert_eq!(seen.iter().filter(|b| !is_old_arm(b)).count(), 4);
    drop(seen);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn run_outputs_may_not_go_into_the_pass_root_and_flags_are_checked() {
    let dir = scratch("flags");
    let good = files(&dir, &["tune", "1"], "http://127.0.0.1:1/v1");
    assert_eq!(parse(&good).unwrap().command, Command::Tune { round: 1 });
    assert_eq!(parse(&good).unwrap().slot, "strong");
    let with = |flag: &str, value: &str| {
        let mut args = good.clone();
        if let Some(at) = args.iter().position(|a| a == flag) {
            args[at + 1] = value.to_owned();
        } else {
            args.extend([flag.to_owned(), value.to_owned()]);
        }
        parse(&args)
    };
    let inside = dir.join("root/outputs").display().to_string();
    assert!(with("--artifacts", &inside).is_err());
    let sneaky = dir.join("x/../root/outputs").display().to_string();
    assert!(with("--artifacts", &sneaky).is_err());
    assert!(with("--cost-tolerance", "0.1").is_err(), "not for tune");
    assert!(with("--base-url", "elsewhere=http://x").is_err());
    assert!(with("--colour", "red").is_err());
    assert!(parse(&["smoke".to_owned()]).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn both_arms_on_chat_completions_pay_the_same_for_a_cached_prompt() {
    let (url, seen) = stub_with(|path, body, _| {
        assert!(path.ends_with("/chat/completions"), "{path}");
        chat_reply(body).to_string()
    });
    let dir = scratch("chat");
    let mut args = files(&dir, &["smoke"], &url);
    let price = json!({"input": 1_000_000, "output": 2_000_000, "cached_input": 100_000});
    let config = json!({
        "version": 1, "runs": 1, "harnesses": ["old", "new"], "total_cap_usd": 10,
        "slots": [
            {"slot": "strong", "model": "gpt-test", "native_tools": true, "cap_usd": 5,
             "price": price.clone()},
            {"slot": "cheap", "model": "gemini-test", "native_tools": false, "cap_usd": 5,
             "price": price}
        ]
    });
    std::fs::write(dir.join("run.json"), config.to_string()).unwrap();
    let mut briefs = [
        brief("plain-02", LAW, None),
        brief("adv-03", SAAS, Some("malformed_steps")),
    ];
    for b in &mut briefs {
        b.allowed_models = vec!["strong".into(), "cheap".into()];
    }
    std::fs::write(dir.join("briefs.jsonl"), write_brief_set(&briefs).unwrap()).unwrap();
    for provider in ["openai", "gemini"] {
        args.extend(["--base-url".to_owned(), format!("{provider}={url}")]);
    }
    args.push("--live".to_owned());
    let keys = |name: &str| {
        ["VYASA_AI_OPENAI_KEY", "VYASA_AI_GEMINI_KEY"]
            .contains(&name)
            .then(|| "test-key".to_owned())
    };
    let mut out = Vec::new();
    execute(&parse(&args).unwrap(), &keys, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    // An override URL for OpenAI changes the limit field the old arm and the
    // new send, so the caller says so.
    assert!(out.contains("warning: --base-url openai="), "{out}");

    for slot in ["strong", "cheap"] {
        for (arm, calls) in [("old", 3), ("new", 4)] {
            for id in ["plain-02", "adv-03"] {
                let path = dir.join(format!(
                    "root/smoke/2026-01-01/measure/{arm}.{slot}/{id}/0.json"
                ));
                let record: Value = serde_json::from_str(
                    &std::fs::read_to_string(&path)
                        .unwrap_or_else(|e| panic!("{}: {e}", path.display())),
                )
                .unwrap();
                assert_eq!(record["accepted"], true, "{arm}.{slot} {record}");
                assert_eq!(record["steps"], calls, "{arm}.{slot} {record}");
                assert_eq!(record["valid_ops"], 1, "{record}");
                assert_eq!(
                    record["usage"]["cached_input_tokens"],
                    40 * calls,
                    "{arm}.{slot} {record}"
                );
                assert_eq!(
                    record["usage"]["input_tokens"],
                    60 * calls,
                    "{arm}.{slot} {record}"
                );
            }
        }
    }
    // The injected step is not sent: the provider saw the same calls for the
    // faulty brief as for the plain one.
    assert_eq!(seen.lock().unwrap().len(), 2 * 2 * (3 + 4));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_old_arm_on_a_model_without_forced_tool_use_counts_the_repair_call() {
    let (url, seen) = stub_with(|_, body, n| {
        let mut answer = reply(body, &usage());
        if n == 0 {
            // Allowed to choose, the model answers in text.
            answer["content"] = json!([{"type": "text", "text": "Sure."}]);
            answer["stop_reason"] = json!("end_turn");
        }
        answer.to_string()
    });
    let dir = scratch("auto");
    let mut old = arm(Harness::Vyasa, &url, &dir);
    old.target.model = "claude-sonnet-5-5".into();
    let out = old
        .run(&brief("plain-02", LAW, None), "claude-sonnet-5-5", 0)
        .unwrap();
    assert_eq!(out.steps, 4);
    assert_eq!(out.usage.input_tokens, 400);
    assert_eq!(out.valid_ops, 1);
    for body in seen.lock().unwrap().iter() {
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["tool_choice"]["type"], "auto", "{body}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_200_that_cannot_be_read_fails_the_run_instead_of_losing_its_cost() {
    for harness in [Harness::Vyasa, Harness::Sarathi] {
        let (url, _) = stub_with(|_, body, n| {
            if n == 0 {
                "{\"id\": \"msg\", \"cont".to_owned()
            } else {
                reply(body, &usage()).to_string()
            }
        });
        let dir = scratch(&format!("unreadable-{harness:?}"));
        let why = arm(harness, &url, &dir)
            .run(&brief("plain-02", LAW, None), "claude-test", 0)
            .unwrap_err();
        assert!(
            why.message.contains("could not be read"),
            "{harness:?}: {}",
            why.message
        );
        assert!(why.partial.artifact.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(unix)]
#[test]
fn a_link_into_the_pass_root_is_refused() {
    let dir = scratch("link");
    std::fs::create_dir_all(dir.join("root/inner")).unwrap();
    std::os::unix::fs::symlink(dir.join("root/inner"), dir.join("elsewhere")).unwrap();
    let mut args = files(&dir, &["smoke"], "http://127.0.0.1:1/v1");
    let at = args.iter().position(|a| a == "--artifacts").unwrap();
    args[at + 1] = dir.join("elsewhere/outputs").display().to_string();
    let why = parse(&args).unwrap_err();
    assert!(why.contains("outside --root"), "{why}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_new_cache_arm_marks_the_prefix_and_caches_the_conversation() {
    for prompt_cache in [false, true] {
        let (url, seen) = stub(usage());
        let dir = scratch(&format!("cache-{prompt_cache}"));
        let mut a = arm(Harness::Sarathi, &url, &dir);
        a.prompt_cache = prompt_cache;
        a.run(&brief("plain-02", LAW, None), "claude-test", 0)
            .unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.len() > 1, "{}", seen.len());
        for body in seen.iter() {
            let v: Value = serde_json::from_str(body).unwrap();
            if prompt_cache {
                let system = v["system"].as_array().expect("system as blocks");
                assert_eq!(
                    system.last().unwrap()["cache_control"],
                    json!({"type": "ephemeral"})
                );
                assert_eq!(v["cache_control"], json!({"type": "ephemeral"}));
            } else {
                assert!(v["system"].is_string(), "{body}");
                assert!(!body.contains("cache_control"), "{body}");
            }
        }
        // Every call sends the same prefix bytes, so the cache can be read.
        let prefix = |b: &str| b[..b.find(r#","messages":"#).unwrap()].to_owned();
        assert!(seen.iter().all(|b| prefix(b) == prefix(&seen[0])));
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn the_measurement_compares_the_harnesses_it_is_told_to() {
    let dir = scratch("compare");
    let mut measure = files(&dir, &["measure"], "http://127.0.0.1:1/v1");
    measure.extend(["--cost-tolerance".to_owned(), "old-spread".to_owned()]);
    let with = |compare: &str| {
        let mut args = measure.clone();
        args.extend(["--compare".to_owned(), compare.to_owned()]);
        parse(&args)
    };
    let options = with("new,new-cache").unwrap();
    assert_eq!(
        options.command,
        Command::Measure {
            cost: Cost::OldSpread,
            old: "new",
            new: "new-cache"
        }
    );
    for bad in ["new", "new,new", "new,cached", "old,"] {
        assert!(with(bad).is_err(), "{bad}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn only_the_placeholder_harness_sends_the_placeholder_rule() {
    use vyasa_ai::theme_studio::PLACEHOLDER_RULE;
    // The rule as it reaches the wire: its first words, before any JSON escaping.
    let marker = &PLACEHOLDER_RULE[2..60];
    for placeholders in [false, true] {
        let (url, seen) = stub(usage());
        let dir = scratch(&format!("ph-{placeholders}"));
        let mut a = arm(Harness::Sarathi, &url, &dir);
        a.prompt_cache = true;
        a.already_met = true;
        a.placeholders = placeholders;
        a.run(&brief("plain-02", LAW, None), "claude-test", 0)
            .unwrap();
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(
            seen.iter().all(|b| b.contains(marker) == placeholders),
            "placeholders {placeholders}"
        );
        let label = if placeholders {
            "new-cache-met-ph"
        } else {
            "new-cache-met"
        };
        assert!(dir.join(format!("{label}.strong")).exists(), "{label}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn only_the_vague_harness_sends_the_vague_policy() {
    use vyasa_ai::theme_studio::{VAGUE_RULE, WHOLE_LOOK_RULE};
    // Words only each rule has, with nothing JSON escapes.
    let vague = "A request naming a mood --";
    let whole = "and `single`. Either way";
    assert!(VAGUE_RULE.contains(vague) && !WHOLE_LOOK_RULE.contains(vague));
    assert!(WHOLE_LOOK_RULE.contains(whole) && !VAGUE_RULE.contains(whole));
    for on in [false, true] {
        let (url, seen) = stub(usage());
        let dir = scratch(&format!("vg-{on}"));
        let mut a = arm(Harness::Sarathi, &url, &dir);
        a.prompt_cache = true;
        a.already_met = true;
        a.placeholders = true;
        a.vague = on;
        a.run(&brief("plain-02", LAW, None), "claude-test", 0)
            .unwrap();
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        assert!(seen.iter().all(|b| b.contains(vague) == on), "vague {on}");
        // The policy replaces the whole-look rule; it is not sent beside it.
        assert!(seen.iter().all(|b| b.contains(whole) != on), "vague {on}");
        let label = if on {
            "new-cache-met-ph-vg"
        } else {
            "new-cache-met-ph"
        };
        assert!(dir.join(format!("{label}.strong")).exists(), "{label}");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_no_change_kind_rule_is_left_out_of_the_starter_check() {
    let mut b = brief("x", LAW, None);
    b.no_change_ok = true;
    let ask = Expect {
        no_change_kind: Some(NoChangeKind::NeedsInput),
        ..Expect::default()
    };
    b.expect = vec![primary(true), ask.clone()];
    assert_eq!(check_briefs(&[b.clone()]), Ok(()));
    // On a change brief it does not count as the rule that fails on the starter.
    b.no_change_ok = false;
    let e = check_briefs(&[b.clone()]).unwrap_err();
    assert!(e.contains("doing nothing passes"), "{e}");
    b.expect = vec![primary(false), ask];
    assert_eq!(check_briefs(&[b]), Ok(()));
}

/// An agent that drops the light text below AA, calls `check`, looks and
/// finishes; sent back, it restores the text, looks again and finishes.
fn self_check_reply(body: &str) -> Value {
    let call = |id: &str, name: &str, input: &Value| json!([{"type": "tool_use", "id": id, "name": name, "input": input}]);
    let text = |light: &str| json!({"ops": [{"op": "patch_tokens", "patch": {"colors": {"text": {"light": light}}}}]});
    let look = json!({"path": "/"});
    let content = if !body.contains("toolu_plan") {
        let plan = json!({"criteria": [{"id": "t", "text": "paler text", "kind": "look"}]});
        call("toolu_plan", "plan", &plan)
    } else if !body.contains("toolu_edit") {
        call("toolu_edit", "edit", &text("#c8c4bc"))
    } else if !body.contains("toolu_check") {
        call("toolu_check", "check", &json!({}))
    } else if !body.contains("toolu_look") {
        call("toolu_look", "look", &look)
    } else if !body.contains("The acceptance check fails") {
        json!([{"type": "text", "text": "Made the text paler."}])
    } else if !body.contains("toolu_fix") {
        call("toolu_fix", "edit", &text("#24251f"))
    } else if !body.contains("toolu_again") {
        call("toolu_again", "look", &look)
    } else {
        json!([{"type": "text", "text": "Put the text back: the paler grey was unreadable."}])
    };
    let stop = if content[0]["type"] == "text" {
        "end_turn"
    } else {
        "tool_use"
    };
    json!({"id": "msg", "type": "message", "role": "assistant", "model": "claude-test",
           "content": content, "stop_reason": stop, "usage": usage()})
}

/// The text of every `tool_result` for `id` in a Messages request body.
fn tool_results(body: &str, id: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(body).unwrap();
    let mut out = Vec::new();
    for m in v["messages"].as_array().into_iter().flatten() {
        for block in m["content"].as_array().into_iter().flatten() {
            if block["type"] == "tool_result" && block["tool_use_id"] == id {
                let c = &block["content"];
                out.push(match c.as_str() {
                    Some(s) => s.to_owned(),
                    None => c
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join(""),
                });
            }
        }
    }
    out
}

#[test]
fn the_self_check_harness_sends_back_a_failing_draft_once_and_never_a_brief_rule() {
    let (url, seen) = stub_with(|_, body, _| self_check_reply(body).to_string());
    let dir = scratch("chk");
    let mut a = arm(Harness::Sarathi, &url, &dir);
    a.prompt_cache = true;
    a.already_met = true;
    a.placeholders = true;
    a.self_check = true;
    let mut b = brief("fragile-x", LAW, None);
    // A rule value the brief text does not hold: it must never reach the model.
    b.expect = vec![serde_json::from_value(
        json!({"token": "/colors/primary/light", "none_of": ["#5a1d7e"]}),
    )
    .unwrap()];
    let out = a.run(&b, "claude-test", 0).unwrap();
    assert!(Structural::default().check(&b, &out).is_ok());
    let seen = seen.lock().unwrap().clone();
    // plan, edit, check, look, finish; the retry turn: fix, look, finish.
    assert_eq!(seen.len(), 8);
    for body in &seen {
        for leak in [
            "#5a1d7e",
            "none_of",
            "\"expect\"",
            "of the brief does not hold",
            "fragile-x",
        ] {
            assert!(!body.contains(leak), "a request carries {leak}");
        }
    }
    let check = tool_results(&seen[3], "toolu_check");
    assert_eq!(check.len(), 1);
    assert!(
        check[0].starts_with("fail: contrast of light text on bg is ")
            && check[0].lines().count() == 1,
        "{}",
        check[0]
    );
    assert!(!seen[4].contains("The acceptance check fails"));
    assert!(seen[5].contains("The acceptance check fails: contrast of light text on bg is "));
    // The saved run says what the self-check did.
    let saved = dir
        .join("new-cache-met-ph-chk.strong")
        .join("fragile-x-0.json");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(saved).unwrap()).unwrap();
    assert_eq!(
        saved["self_check"],
        json!({"checks": 1, "retried": true, "fails_at_end": null})
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_harness_without_the_self_check_offers_no_check_tool() {
    let (url, seen) = stub(usage());
    let dir = scratch("no-chk");
    let mut a = arm(Harness::Sarathi, &url, &dir);
    a.prompt_cache = true;
    a.already_met = true;
    a.placeholders = true;
    a.run(&brief("plain-02", LAW, None), "claude-test", 0)
        .unwrap();
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|b| !b.contains("\"name\":\"check\"")));
    let saved = dir.join("new-cache-met-ph.strong").join("plain-02-0.json");
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(saved).unwrap()).unwrap();
    assert!(saved["self_check"].is_null());
    let _ = std::fs::remove_dir_all(dir);
}
