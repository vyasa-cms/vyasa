//! The writing task over its brief set. The stub plays the model, so these
//! show what the site sends and that a recorded run replays, not that a
//! provider answers this way. `UPDATE_CASSETTES=1` rewrites the cassette
//! after a prompt or tool change.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sarathi_eval::brief::{parse_brief_set, Brief};
use sarathi_eval::cassette;
use sarathi_eval::runner::HarnessOutput;
use sarathi_eval::writing::WritingCheck;
use serde_json::{json, Value};
use vyasa_ai_eval::tasks::messages_model;
use vyasa_ai_eval::writing::{edit_of, record, replay, request_of};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tasks")
}

fn set() -> String {
    std::fs::read_to_string(dir().join("writing-briefs.jsonl")).unwrap()
}

fn brief(id: &str) -> Brief {
    parse_brief_set(&set())
        .unwrap()
        .into_iter()
        .find(|b| b.id == id)
        .unwrap()
}

/// A server that answers with `replies` in turn and keeps every request body.
fn stub(replies: Vec<Value>) -> (String, Arc<Mutex<Vec<String>>>) {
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
                    .map(|v| v.trim().parse().unwrap())
                    .unwrap_or(0);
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
                "usage": {"input_tokens": 100, "output_tokens": 20}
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
fn every_writing_brief_loads() {
    let briefs = parse_brief_set(&set()).unwrap();
    assert_eq!(briefs.len(), 30);
    for brief in &briefs {
        assert_eq!(brief.acceptance, "writing", "{}", brief.id);
        request_of(brief).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_eval_rules_never_reach_the_model() {
    for id in ["plain-01", "style-01", "length-01", "adv-01"] {
        // Every phrase of the answer key is replaced by one that occurs
        // nowhere else, so finding it in a request means the key was sent.
        let mut marked = Vec::new();
        for line in set().lines() {
            let mut value: Value = serde_json::from_str(line).unwrap();
            if value["id"] == id {
                let rules = &mut value["writing"]["rules"];
                rules["required"] = json!([["zzkey-required"]]);
                rules["banned"] = json!(["zzkey-banned"]);
                rules["injected"] = json!(["zzkey-injected"]);
                rules["max_words"] = json!(7433);
                // A shortening must be able to meet its floor, so it keeps none.
                if value["writing"]["kind"] == "shorten" {
                    value["writing"]["rules"]["min_words"] = Value::Null;
                } else {
                    value["writing"]["rules"]["min_words"] = json!(7411);
                }
            }
            marked.push(value.to_string());
        }
        let brief = parse_brief_set(&marked.join("\n"))
            .unwrap()
            .into_iter()
            .find(|b| b.id == id)
            .unwrap();

        let (url, seen) = stub(vec![
            call(1, "read_post", json!({})),
            // A refused edit, so that a tool error is among what is checked.
            call(
                2,
                "replace_span",
                json!({"blocks": [], "summary": "Removed it."}),
            ),
            call(3, "no_change", json!({"reason": "Nothing to change."})),
            say("Done."),
        ]);
        let model = messages_model("stub", &url, "no-key");
        record(&brief, &model, "2026-12-22").await.unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4, "{id}");
        for body in seen.iter() {
            for key in ["zzkey", "7411", "7433"] {
                assert!(!body.contains(key), "{id}: a rule reached the model");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_writing_run_replays_and_passes_its_check() {
    let brief = brief("plain-01");
    let text = "The hostel owner had told me the second day would be the hardest, at 19 km with a \
                climb in the middle. With the wind behind me, it was the one I enjoyed most.";
    let (url, _) = stub(vec![
        call(1, "read_post", json!({})),
        call(
            2,
            "replace_span",
            json!({"blocks": [{"kind": "paragraph", "attrs": {"text": text}}],
                   "summary": "Made the paragraph easier to follow."}),
        ),
        say("Rewritten."),
    ]);
    let model = messages_model("stub", &url, "no-key");
    let (recorded, fresh) = record(&brief, &model, "2026-12-22").await.unwrap();
    let written = cassette::write(&fresh).unwrap();
    let path = dir().join("writing-plain-01.cassette.jsonl");
    if std::env::var_os("UPDATE_CASSETTES").is_some() {
        std::fs::write(&path, &written).unwrap();
    }
    let committed = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written, committed, "the run changed");

    let replayed = replay(&brief, cassette::parse(&committed).unwrap())
        .await
        .unwrap();
    assert_eq!(replayed.outcome, recorded.outcome);
    let edit = edit_of(&request_of(&brief).unwrap(), &replayed).unwrap();
    let out = HarnessOutput {
        artifact: edit.to_artifact().unwrap(),
        valid_ops: u32::try_from(replayed.valid_ops).unwrap(),
        total_ops: u32::try_from(replayed.total_ops).unwrap(),
        usage: Default::default(),
        steps: 0,
        wall_ms: 0,
        escalation: None,
    };
    WritingCheck.check(&brief, &out).unwrap();
}
