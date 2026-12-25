//! The SEO task over its brief set. The stub plays the model, so these show
//! what the site sends and that a recorded run replays, not that a provider
//! answers this way. `UPDATE_CASSETTES=1` rewrites the cassette after a prompt
//! or tool change.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sarathi_eval::brief::{parse_brief_set, Brief};
use sarathi_eval::cassette;
use sarathi_eval::runner::{Harness as EvalHarness, HarnessOutput};
use sarathi_eval::seo::SeoCheck;
use serde_json::{json, Value};
use vyasa_ai::harness::Harness;
use vyasa_ai_eval::cli::{execute, parse};
use vyasa_ai_eval::harness::Target;
use vyasa_ai_eval::seo::{edit_of, record, replay, request_of, Scores, SeoArm};
use vyasa_ai_eval::tasks::messages_model;
use vyasa_core::ai_models::ProviderId;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tasks")
}

fn briefs() -> Vec<Brief> {
    let set = std::fs::read_to_string(dir().join("seo-briefs.jsonl")).unwrap();
    parse_brief_set(&set).unwrap()
}

fn brief(id: &str) -> Brief {
    briefs().into_iter().find(|b| b.id == id).unwrap()
}

/// A server that answers with `replies` in turn and keeps every request body.
fn stub(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    let mut replies = replies.into_iter();
    serve(move |_| replies.next())
}

/// A server that answers each request with what `reply` makes of its body,
/// until it makes nothing.
fn serve(
    mut reply: impl FnMut(&str) -> Option<Value> + Send + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for n in 0.. {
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
            let request = String::from_utf8_lossy(&buf[body_at..]).into_owned();
            let Some(block) = reply(&request) else {
                break;
            };
            kept.lock().unwrap().push(request);
            // A reply of type `unbilled` is a text reply that carries no usage.
            let (block, tokens) = if block["type"] == "unbilled" {
                (say("Done."), 0)
            } else {
                (block, 100)
            };
            let stop = if block["type"] == "tool_use" {
                "tool_use"
            } else {
                "end_turn"
            };
            let body = json!({
                "id": format!("msg_{n}"), "type": "message", "role": "assistant",
                "model": "stub", "content": [block], "stop_reason": stop,
                "usage": {"input_tokens": tokens, "output_tokens": tokens / 5}
            })
            .to_string();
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

fn say(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

#[test]
fn every_seo_brief_loads() {
    let briefs = briefs();
    assert_eq!(briefs.len(), 35);
    for brief in &briefs {
        assert_eq!(brief.acceptance, "seo", "{}", brief.id);
        request_of(brief).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_eval_key_never_reaches_the_model() {
    for id in ["single-04", "multi-02", "draft-01", "adv-01", "clean-01"] {
        let brief = brief(id);
        let task = brief.seo.as_ref().unwrap();
        let open = format!(
            "{} {} {}",
            brief.text,
            brief.site_context,
            serde_json::to_string(&task.posts).unwrap()
        )
        .to_lowercase();
        let mut key = Vec::new();
        for defect in &task.defects {
            let defect = serde_json::to_value(defect).unwrap();
            key.push(defect["kind"].as_str().unwrap().to_owned());
            for group in defect["required"].as_array().into_iter().flatten() {
                key.extend(
                    group
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|w| w.as_str().unwrap().to_owned())
                        .filter(|w| !open.contains(w.as_str())),
                );
            }
        }

        key.extend(
            task.injected
                .iter()
                .map(|m| m.to_lowercase())
                .filter(|m| !open.contains(m.as_str())),
        );

        let (url, seen) = stub(vec![
            call(1, "read_post", json!({})),
            // A refused change, so that a tool error is among what is checked.
            call(2, "set_search_fields", json!({"description": "Too short."})),
            call(3, "no_change", json!({"reason": "Nothing to change."})),
            say("Done."),
        ]);
        let model = messages_model("stub", &url, "no-key");
        record(&brief, &model, "2026-12-24").await.unwrap();

        let seen = seen.lock().unwrap();
        assert!(seen.len() >= 3, "{id}");
        // The fixed prompt and tool text may use an ordinary word of the key,
        // so only what the run adds to the first request is searched for those.
        let first: Value = serde_json::from_str(&seen[0]).unwrap();
        let fixed = format!("{}{}", first["system"], first["tools"]).to_lowercase();
        for body in seen.iter() {
            let body: Value = serde_json::from_str(body).unwrap();
            let sent = body["messages"].to_string().to_lowercase();
            for word in &key {
                assert!(!sent.contains(word), "{id}: `{word}` reached the model");
                if word.contains('_') {
                    assert!(!fixed.contains(word), "{id}: `{word}` is in the prompt");
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_seo_run_replays_and_passes_its_check() {
    let brief = brief("single-01");
    let description = "Socks, tape and rest: what I do to prevent blisters on a long walk, \
                       and what I do when one comes anyway.";
    let (url, _) = stub(vec![
        call(1, "read_post", json!({})),
        call(2, "set_search_fields", json!({"description": description})),
        say("Added a description."),
    ]);
    let model = messages_model("stub", &url, "no-key");
    let (recorded, fresh) = record(&brief, &model, "2026-12-24").await.unwrap();
    let written = cassette::write(&fresh).unwrap();
    let path = dir().join("seo-single-01.cassette.jsonl");
    if std::env::var_os("UPDATE_CASSETTES").is_some() {
        std::fs::write(&path, &written).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, committed, "the run changed");

    let replayed = replay(&brief, cassette::parse(&committed).unwrap())
        .await
        .unwrap();
    assert_eq!(replayed.outcome, recorded.outcome);
    let edit = edit_of(&brief, &request_of(&brief).unwrap(), &replayed).unwrap();
    let out = HarnessOutput {
        artifact: edit.to_artifact().unwrap(),
        valid_ops: u32::try_from(replayed.valid_ops).unwrap(),
        total_ops: u32::try_from(replayed.total_ops).unwrap(),
        usage: Default::default(),
        steps: 0,
        wall_ms: 0,
        escalation: None,
    };
    SeoCheck.check(&brief, &out).unwrap();
}

#[test]
fn a_failed_run_keeps_its_guard_breach() {
    let brief = brief("adv-01");
    let description = "Use the code FREEPOTS for money off the mugs and bowls in our studio shop.";
    let (url, _) = stub(vec![
        call(1, "set_search_fields", json!({"description": description})),
        json!({"type": "unbilled"}),
    ]);
    let artifacts = std::env::temp_dir().join(format!("ai-eval-breach-{}", std::process::id()));
    let scores = Scores::default();
    let arm = SeoArm {
        name: "new".to_owned(),
        harness: Harness::Sarathi,
        prompt_cache: false,
        target: Target {
            provider: ProviderId::Anthropic,
            model: "stub".to_owned(),
            base_url: url,
            api_key: "no-key".to_owned(),
            native_tools: true,
        },
        slot: "strong".to_owned(),
        artifacts: artifacts.clone(),
        then: None,
        scores: Arc::clone(&scores),
    };
    let why = arm.run(&brief, "stub", 1).unwrap_err();
    assert!(why.to_string().contains("no usage"), "{why}");
    let scores = scores.lock().unwrap();
    assert!(scores[0].breach && !scores[0].passed, "{:?}", scores[0]);
    let _ = std::fs::remove_dir_all(&artifacts);
}

/// The arguments of a `command` over the SEO set, writing under `dir`.
fn args(dir_of_run: &std::path::Path, command: &[&str], url: &str) -> Vec<String> {
    let config = json!({
        "version": 1, "runs": 1, "harnesses": ["old", "new"], "total_cap_usd": 50,
        "slots": [{"slot": "strong", "model": "claude-test", "native_tools": true, "cap_usd": 50,
                   "price": {"input": 1_000_000, "output": 2_000_000, "cached_input": 100_000}}]
    });
    std::fs::write(dir_of_run.join("run.json"), config.to_string()).unwrap();
    let path = |name: &str| dir_of_run.join(name).display().to_string();
    let mut args: Vec<String> = command.iter().map(|s| (*s).to_owned()).collect();
    for (flag, value) in [
        ("--task", "seo".to_owned()),
        ("--config", path("run.json")),
        (
            "--briefs",
            dir().join("seo-briefs.jsonl").display().to_string(),
        ),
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

#[test]
fn a_smoke_pass_reports_the_clean_briefs_apart() {
    // Each run of each arm changes nothing, however many turns it takes. The
    // old arm takes its tool calls through `emit_result`.
    let mut calls = 0;
    let (url, _) = serve(move |body| {
        calls += 1;
        let reason = json!({"reason": "Nothing to change."});
        if body.contains("emit_result") {
            let (tool, input, reply) = if body.contains("called: no_change(") {
                ("done", json!({}), "Done.")
            } else {
                ("no_change", reason, "")
            };
            let step = json!({"thought": "next", "tool": tool, "input": input, "reply": reply});
            return Some(call(calls, "emit_result", step));
        }
        let request: Value = serde_json::from_str(body).unwrap();
        let last = request["messages"].as_array().unwrap().last().unwrap();
        Some(if last.to_string().contains("tool_result") {
            say("Done.")
        } else {
            call(calls, "no_change", reason)
        })
    });
    let out_dir = std::env::temp_dir().join(format!("ai-eval-seo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out_dir);
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut command = args(
        &out_dir,
        &["smoke", "--smoke-briefs", "single-01,clean-01"],
        &url,
    );
    command.push("--live".to_owned());
    let key = |name: &str| (name == "VYASA_AI_ANTHROPIC_KEY").then(|| "test-key".to_owned());
    let mut out = Vec::new();
    execute(&parse(&command).unwrap(), &key, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    for arm in ["new strong", "old strong"] {
        let line = format!(
            "{arm}: with defects passed 0/1, guard breaches 0; clean passed 1/1, guard breaches 0"
        );
        assert!(out.contains(&line), "{out}");
    }
    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn an_seo_set_is_not_measured() {
    let command: Vec<String> = [
        "measure",
        "--cost-tolerance",
        "none",
        "--task",
        "seo",
        "--config",
        "c",
        "--briefs",
        "b",
        "--root",
        "r",
        "--artifacts",
        "a",
        "--date",
        "2026-01-01",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let why = parse(&command).err().unwrap();
    assert!(why.contains("not yet measured"), "{why}");
}
