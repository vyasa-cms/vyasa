//! A local stand-in for the Anthropic Messages API, for tests that run an
//! agent through the server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub type Script = Arc<Mutex<std::vec::IntoIter<String>>>;

/// Models the stub answers with a server error, without using up the script.
pub static DOWN: Mutex<Vec<&str>> = Mutex::new(Vec::new());

/// A Messages API stub: each call gets the next answer of the current
/// script; every request body is kept, in order. `count_tokens` answers
/// without using up the script.
pub async fn stub() -> (String, Script, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let script: Script = Arc::new(Mutex::new(Vec::new().into_iter()));
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let (answers, seen) = (script.clone(), bodies.clone());
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (answers, seen) = (answers.clone(), seen.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 16_384];
                let (path, body) = loop {
                    let k = sock.read(&mut tmp).await.unwrap();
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
                        let path = head.split(' ').nth(1).unwrap().to_owned();
                        let body = buf[end + 4..end + 4 + len].to_vec();
                        break (path, body);
                    }
                };
                let (status, answer) = if path.ends_with("/count_tokens") {
                    ("200 OK", r#"{"input_tokens":100}"#.to_owned())
                } else {
                    let call: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let down = DOWN.lock().unwrap().iter().any(|m| call["model"] == *m);
                    seen.lock().unwrap().push(call);
                    if down {
                        (
                            "500 Internal Server Error",
                            r#"{"type":"error","error":{"type":"api_error","message":"down"}}"#
                                .to_owned(),
                        )
                    } else {
                        match answers.lock().unwrap().next() {
                            Some(a) => {
                                if let Some(error) = a.strip_prefix(REFUSED) {
                                    ("400 Bad Request", error.to_owned())
                                } else if let Some(error) = a.strip_prefix(BUSY) {
                                    ("503 Service Unavailable", error.to_owned())
                                } else {
                                    ("200 OK", a)
                                }
                            }
                            // Over-calling shows up as a failed run, not a hang.
                            None => (
                                "400 Bad Request",
                                r#"{"type":"error","error":{"type":"invalid_request_error","message":"unscripted call"}}"#
                                    .to_owned(),
                            ),
                        }
                    }
                };
                let (wait, answer) = split_wait(&answer);
                tokio::time::sleep(wait).await;
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (url, script, bodies)
}

const REFUSED: &str = "refused:";

/// The provider refuses the call and says `message`.
pub fn refused(message: &str) -> String {
    let error = serde_json::json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": message},
    });
    format!("{REFUSED}{error}")
}

const BUSY: &str = "busy:";

/// The provider has no capacity: an error that a client may retry.
pub fn busy() -> String {
    let error = serde_json::json!({
        "type": "error",
        "error": {"type": "overloaded_error", "message": "Overloaded"},
    });
    format!("{BUSY}{error}")
}

const WAIT: &str = "wait-ms:";

/// `answer`, sent only after `ms` milliseconds.
pub fn slow(ms: u64, answer: &str) -> String {
    format!("{WAIT}{ms}\n{answer}")
}

fn split_wait(scripted: &str) -> (Duration, &str) {
    scripted
        .strip_prefix(WAIT)
        .and_then(|rest| rest.split_once('\n'))
        .map_or((Duration::ZERO, scripted), |(ms, answer)| {
            (Duration::from_millis(ms.parse().unwrap()), answer)
        })
}

/// A Messages answer: optional text, then tool calls `(id, name, input)`.
pub fn answer(text: Option<&str>, calls: &[(&str, &str, Value)]) -> String {
    let mut content: Vec<Value> = text
        .map(|t| json!({"type": "text", "text": t}))
        .into_iter()
        .collect();
    for (id, name, input) in calls {
        content.push(json!({"type": "tool_use", "id": id, "name": name, "input": input}));
    }
    let stop = if calls.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    json!({
        "id": "msg_01", "type": "message", "role": "assistant", "model": MODEL,
        "content": content, "stop_reason": stop,
        "usage": {"input_tokens": 12, "output_tokens": 5}
    })
    .to_string()
}

/// `answer` from a gateway that leaves out what the call used.
pub fn without_usage(answer: &str) -> String {
    let mut answer: Value = serde_json::from_str(answer).unwrap();
    answer.as_object_mut().unwrap().remove("usage").unwrap();
    answer.to_string()
}

pub const MODEL: &str = "claude-haiku-4-5";

/// One step of Vyasa's own loop: its forced `emit_result` with a step.
pub fn vyasa_step(tool: &str, input: &Value, reply: &str) -> String {
    answer(
        None,
        &[(
            "t1",
            "emit_result",
            json!({"thought": "step", "tool": tool, "input": input, "reply": reply}),
        )],
    )
}

pub fn load(script: &Script, answers: Vec<String>) {
    *script.lock().unwrap() = answers.into_iter();
}
