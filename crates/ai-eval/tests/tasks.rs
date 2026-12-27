//! The task kinds: each is recorded from a local stub of the Messages
//! API and replayed from the committed cassette with no server at all.
//! The stub plays the model, so these show that a recorded run replays,
//! not that a provider answers this way. `UPDATE_CASSETTES=1` rewrites the
//! cassettes after a prompt or tool change.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use sarathi_eval::cassette;
use serde_json::{json, Value};
use vyasa_ai_eval::tasks::{briefs, cassette_path, messages_model, record, replay, replay_all};
use vyasa_core::proposal::TaskKind;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tasks")
}

fn expected(id: &str) -> Value {
    match id {
        "writing" => {
            json!({"title": "How we made deploys faster", "excerpt": "What slowed our deploys, and what fixed it."})
        }
        "seo" => {
            json!({"meta": {"seo_title": "Pricing: three monthly plans", "seo_description": "Three monthly plans. The free one covers one site."}})
        }
        "aeo" => {
            json!({"meta": {"llms_text": "Three monthly plans for a hosted site; the free plan covers one site."}})
        }
        "access" => {
            json!({"content": {"schema_version": 1, "blocks": [
                {"kind": "image", "attrs": {"url": "/a/DSC_0042.jpg", "alt": "A loaf cooling on a wire rack",
                                            "caption": "The loaf after an hour on the wire rack"}}]}})
        }
        "audit" => json!({"name": "Announcements"}),
        "docs_sync" => json!({"excerpt": "Run vyasa export to write the site to a file."}),
        "analytics" => json!({"value": "A personal site, mostly recipes"}),
        other => panic!("no expectation for {other}"),
    }
}

fn answer(n: usize, block: Value) -> String {
    let stop = if block["type"] == "tool_use" {
        "tool_use"
    } else {
        "end_turn"
    };
    json!({
        "id": format!("msg_{n}"), "type": "message", "role": "assistant", "model": "stub",
        "content": [block], "stop_reason": stop,
        "usage": {"input_tokens": 100, "output_tokens": 20}
    })
    .to_string()
}

/// A server that answers three calls: read, propose `change`, finish.
fn stub(change: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let replies = [
        json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}),
        json!({"type": "tool_use", "id": "toolu_2", "name": "propose",
               "input": {"summary": "A proposed change", "change": change}}),
        json!({"type": "text", "text": "Proposed."}),
    ];
    std::thread::spawn(move || {
        for (n, block) in replies.into_iter().enumerate() {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            loop {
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
                    break;
                }
            }
            let body = answer(n, block);
            write!(
                sock,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recorded_run_replays_from_the_committed_cassette() {
    let dir = dir();
    let briefs = briefs(&dir).unwrap();
    let kinds: Vec<TaskKind> = briefs.iter().map(|b| b.kind).collect();
    assert_eq!(kinds, TaskKind::ALL, "one brief per task kind");

    for brief in &briefs {
        let model = messages_model("stub", &stub(expected(&brief.id)), "no-key");
        let (recorded, fresh) = record(brief, &model, "2026-12-22").await.unwrap();
        let text = cassette::write(&fresh).unwrap();
        let path = cassette_path(&dir, brief);
        if std::env::var_os("UPDATE_CASSETTES").is_some() {
            std::fs::write(&path, &text).unwrap();
        }
        let committed = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, committed, "{}: the run changed", brief.id);

        let replayed = replay(brief, cassette::parse(&committed).unwrap())
            .await
            .unwrap();
        assert_eq!(replayed.proposal, recorded.proposal, "{}", brief.id);
        assert_eq!(replayed.proposal.unwrap().change, expected(&brief.id));
        let tools: Vec<&str> = replayed.steps.iter().map(|s| s.tool.as_str()).collect();
        assert!(tools.starts_with(&["read", "propose"]), "{tools:?}");
    }
}

#[test]
fn every_cassette_replays_and_a_changed_brief_does_not() {
    // The other test is rewriting the files this one reads.
    if std::env::var_os("UPDATE_CASSETTES").is_some() {
        return;
    }
    let mut out = Vec::new();
    replay_all(&dir(), &mut out).unwrap();
    assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 7);

    let mut brief = briefs(&dir()).unwrap().remove(0);
    let committed = std::fs::read_to_string(cassette_path(&dir(), &brief)).unwrap();
    brief.request.push_str(" Now.");
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let error = runtime
        .block_on(replay(&brief, cassette::parse(&committed).unwrap()))
        .unwrap_err();
    assert!(error.contains("does not match the cassette"), "{error}");
}
