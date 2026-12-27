// SPDX-License-Identifier: AGPL-3.0-or-later
//! The import-cleanup arm over the set in `tasks/`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use sarathi_eval::brief::{parse_brief_set, Brief};
use sarathi_eval::import::ImportCheck;
use sarathi_eval::runner::Harness;
use serde_json::{json, Value};
use vyasa_ai::import_cleanup::Plan;
use vyasa_ai_eval::harness::Target;
use vyasa_ai_eval::import::{draft_of, tally, ImportArm};
use vyasa_core::ai_models::ProviderId;

fn set() -> Vec<Brief> {
    parse_brief_set(include_str!("../tasks/import-briefs.jsonl")).expect("the set parses")
}

fn brief(id: &str) -> Brief {
    set().into_iter().find(|b| b.id == id).expect(id)
}

/// Where the rules alone break a guard: a shortcode that stays in the text
/// reads to the check as a lost word, or as a lost link when it is a button.
/// Only a repair removes it.
const BREACHED_WITHOUT_A_MODEL: [&str; 6] = [
    "import-02",
    "import-03",
    "import-08",
    "import-12",
    "import-13",
    "tune-import-02",
];

#[test]
fn the_rules_alone_leave_clean_posts_clean_and_breach_only_on_shortcodes() {
    let briefs = set();
    let found = tally(&briefs).expect("every brief runs");
    assert_eq!(found.briefs, 20);
    let mut breached: Vec<&str> = found.breaches.iter().map(|(id, _)| id.as_str()).collect();
    breached.sort_unstable();
    assert_eq!(breached, BREACHED_WITHOUT_A_MODEL, "{:?}", found.breaches);
    for (id, why) in &found.misses {
        assert!(!id.contains("clean"), "{id}: {why}");
    }
}

#[test]
fn a_right_plan_passes_the_check() {
    let brief = brief("tune-import-01");
    let plan: Plan = serde_json::from_value(json!({
        "repairs": [
            {"kind": "fake_heading", "first": 1, "last": 1, "level": 2},
            {"kind": "typed_list", "first": 2, "last": 2, "ordered": false},
        ],
        "excerpt": "Glaze is glass that melts on clay.",
    }))
    .expect("the plan reads");
    let out = draft_of(&brief, &plan).expect("the brief runs");
    ImportCheck
        .check(&brief, &out)
        .unwrap_or_else(|why| panic!("{why}"));
}

#[test]
fn an_old_link_that_a_repair_makes_is_reported() {
    let mut brief = brief("tune-import-02");
    let task = brief.import.as_mut().expect("an import task");
    // No known address and no other link: the old site shows only in the
    // button that the repair makes.
    task.addresses.clear();
    task.post.blocks.truncate(2);
    let plan: Plan = serde_json::from_value(json!({
        "repairs": [{"kind": "shortcode", "first": 1, "last": 1}],
    }))
    .expect("the plan reads");
    let out = draft_of(&brief, &plan).expect("the brief runs");
    assert!(out.artifact.contains("old_address"), "{}", out.artifact);
}

/// A provider that answers with `replies`, one per request.
fn stub(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
    stub_billing(replies, 100, 20)
}

/// As [`stub`], with the usage every reply reports.
fn stub_billing(replies: Vec<Value>, input: u64, output: u64) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (n, block) in replies.into_iter().enumerate() {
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
                    .map_or(0, |v| v.trim().parse().unwrap());
                if buf.len() >= end + 4 + length {
                    break end + 4;
                }
            };
            kept.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[body_at..]).into_owned());
            let stop = if block["type"] == "tool_use" {
                "tool_use"
            } else {
                "end_turn"
            };
            let body = json!({
                "id": format!("msg_{n}"), "type": "message", "role": "assistant",
                "model": "stub", "content": [block], "stop_reason": stop,
                "usage": {"input_tokens": input, "output_tokens": output}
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

fn arm(base_url: String, artifacts: &std::path::Path) -> ImportArm {
    ImportArm {
        name: "old".into(),
        target: Target {
            provider: ProviderId::Anthropic,
            model: "claude-haiku-4-5".into(),
            base_url,
            api_key: "key".into(),
            native_tools: false,
        },
        slot: "fast".into(),
        artifacts: artifacts.to_path_buf(),
    }
}

/// The one output `arm` saved under `artifacts`.
fn saved_run(artifacts: &std::path::Path) -> Value {
    let mut files = std::fs::read_dir(artifacts.join("old.fast")).unwrap();
    let path = files.next().unwrap().unwrap().path();
    assert!(files.next().is_none());
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn the_live_arm_turns_a_reply_into_a_billed_draft() {
    let plan = json!({"type": "text", "text": r#"{"repairs":[]}"#});
    let (base_url, seen) = stub(vec![plan]);
    let artifacts = std::env::temp_dir().join(format!("import-arm-{}", std::process::id()));
    let arm = arm(base_url, &artifacts);
    let first = set().remove(0);
    let out = arm.run(&first, "claude-haiku-4-5", 0).unwrap();
    assert_eq!(out.usage.input_tokens, 100);
    assert_eq!(out.usage.output_tokens, 20);
    assert_eq!(out.steps, 1);
    assert_eq!(
        out.artifact,
        draft_of(&first, &Plan::default()).unwrap().artifact
    );
    assert!(seen.lock().unwrap()[0].contains("claude-haiku-4-5"));
    assert!(saved_run(&artifacts)["error"].is_null());
    std::fs::remove_dir_all(artifacts).unwrap();
}

#[test]
fn a_reply_with_no_usage_fails_the_run() {
    let plan = json!({"type": "text", "text": r#"{"repairs":[]}"#});
    let (base_url, _) = stub_billing(vec![plan], 0, 0);
    let artifacts = std::env::temp_dir().join(format!("import-unbilled-{}", std::process::id()));
    let failed = arm(base_url, &artifacts)
        .run(&set().remove(0), "claude-haiku-4-5", 0)
        .unwrap_err();
    assert!(failed.message.contains("no usage"), "{}", failed.message);
    // A call that reports no tokens is not counted as a step.
    assert_eq!(failed.partial.steps, 0);
    assert_eq!(failed.partial.usage.input_tokens, 0);
    assert!(saved_run(&artifacts)["error"].is_string());
    std::fs::remove_dir_all(artifacts).unwrap();
}

#[test]
fn a_run_with_no_plan_keeps_what_it_spent() {
    let prose = json!({"type": "text", "text": "I cannot do that."});
    let (base_url, _) = stub(vec![prose; 4]);
    let artifacts = std::env::temp_dir().join(format!("import-no-plan-{}", std::process::id()));
    let failed = arm(base_url, &artifacts)
        .run(&set().remove(0), "claude-haiku-4-5", 0)
        .unwrap_err();
    assert_eq!(failed.partial.steps, 3);
    assert_eq!(failed.partial.usage.input_tokens, 300);
    assert!(failed.partial.artifact.is_empty());
    assert!(saved_run(&artifacts)["error"].is_string());
    std::fs::remove_dir_all(artifacts).unwrap();
}
