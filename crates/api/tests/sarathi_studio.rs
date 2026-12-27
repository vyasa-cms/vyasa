//! Theme Studio on the Sarathi harness, through the server: a registered
//! Anthropic model (a local stub of the Messages API), `ai_harness` set
//! over REST, a chat message queued as a job and answered on the draft.
//!
//! This is the path a site takes, not `harness::run` called directly: the
//! option is read per request, the model and its key come from the
//! registry, the job worker runs the agent, `look` renders through the
//! server, the reply and proposal land on the draft, and every model call
//! is a usage row. A finish before a fresh `look` is sent back; switching
//! the option back to `vyasa` runs Vyasa's own loop, without a `plan` tool.
//! The page composer follows the same option.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use std::time::{Duration, Instant};

use common::stub::{answer, load, stub, vyasa_step, DOWN, MODEL};
use serde_json::{json, Value};
use sqlx::PgPool;
use vyasa_db::{models::Role, repo::NewUser, repo::UsersRepo};
use vyasa_testkit::{TestDb, TestServer};

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    }
}

fn json_body(r: ureq::Response) -> Value {
    r.into_json().unwrap()
}

fn login(base: &str, email: &str) -> String {
    let resp = http(
        ureq::post(format!("{base}/api/v1/auth/login").as_str())
            .send_json(json!({"email": email, "password": "pw-secret-1"})),
    );
    assert_eq!(resp.status(), 200, "login {email}");
    let token = resp
        .all("set-cookie")
        .join("; ")
        .split(';')
        .next()
        .and_then(|kv| kv.split('=').nth(1))
        .unwrap()
        .to_string();
    format!("vy_session={token}")
}

async fn seed(pool: &PgPool) {
    let hash = vyasa_core::user::password::hash_password("pw-secret-1").unwrap();
    UsersRepo::new(pool.clone())
        .insert(&NewUser {
            id: 86_001,
            email: "sarathi-admin@example.com",
            username: "sarathiadmin",
            display_name: "Sarathi Admin",
            password_hash: Some(&hash),
            role: Role::Admin,
            bio: "",
        })
        .await
        .expect("admin");
}

fn get(base: &str, cookie: &str, path: &str) -> ureq::Response {
    http(
        ureq::get(format!("{base}{path}").as_str())
            .set("Cookie", cookie)
            .call(),
    )
}

fn send(method: &str, base: &str, cookie: &str, path: &str, body: Value) -> ureq::Response {
    http(
        ureq::request(method, format!("{base}{path}").as_str())
            .set("Cookie", cookie)
            .send_json(body),
    )
}

fn plan_call(id: &str) -> (&str, &'static str, Value) {
    (
        id,
        "plan",
        json!({"criteria": [{"id": "red", "text": "the primary colour is red", "kind": "look"}]}),
    )
}

fn red_ops() -> Value {
    json!([{"op": "patch_tokens", "patch": {"colors": {"primary": {"light": "#b91c1c", "dark": "#fca5a5"}}}}])
}

fn edit_call(id: &str) -> (&str, &'static str, Value) {
    (id, "edit", json!({"ops": red_ops()}))
}

fn look_call(id: &str) -> (&str, &'static str, Value) {
    (id, "look", json!({"path": "/"}))
}

/// Asks the draft's assistant and waits for the job to settle; returns the
/// draft's final status and its newest message.
fn ask(base: &str, admin: &str, draft: i64, text: &str) -> (String, Value) {
    let queued = send(
        "POST",
        base,
        admin,
        &format!("/api/v1/themes/drafts/{draft}/chat"),
        json!({"message": text}),
    );
    assert!(
        queued.status() < 300,
        "chat refused: {} {}",
        queued.status(),
        queued.into_string().unwrap()
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let d = json_body(get(base, admin, &format!("/api/v1/themes/drafts/{draft}")));
        let status = d["status"].as_str().unwrap_or_default().to_owned();
        if status == "ready" || status == "failed" {
            let messages = json_body(get(
                base,
                admin,
                &format!("/api/v1/themes/drafts/{draft}/messages"),
            ));
            let last = messages.as_array().unwrap().last().cloned().unwrap();
            if last["role"] == "assistant" {
                return (status, last);
            }
        }
        assert!(Instant::now() < deadline, "the run did not settle: {d}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|t| {
            t.iter()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Waits for `want` theme-studio usage rows.
async fn usage_rows(pool: &PgPool, want: i64) {
    usage_rows_for(pool, "theme-studio", want).await;
}

/// Waits for `want` usage rows of `purpose` (the sink writes them from a
/// spawned task); on a timeout, fails with every row there is.
async fn usage_rows_for(pool: &PgPool, purpose: &str, want: i64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM ai_logs WHERE purpose = $1")
            .bind(purpose)
            .fetch_one(pool)
            .await
            .unwrap();
        if n == want {
            return;
        }
        if Instant::now() > deadline {
            let rows: Vec<(String, String, String, i32, i32)> = sqlx::query_as(
                "SELECT provider, model, purpose, prompt_tokens, completion_tokens FROM ai_logs",
            )
            .fetch_all(pool)
            .await
            .unwrap();
            panic!("{n} {purpose} usage rows, want {want}; all rows: {rows:?}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn theme_studio_runs_on_sarathi_through_the_server() {
    let (url, script, bodies) = stub().await;
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys")
        .start();
    let base = server.base();
    let admin = login(base, "sarathi-admin@example.com");

    // The model comes from the registry: Anthropic's key and base, as an
    // operator enters them, pointed at the stub.
    let saved = send(
        "PUT",
        base,
        &admin,
        "/api/v1/ai/providers/anthropic",
        json!({"api_key": "sk-ant-test-0000", "base_url": format!("{url}/v1")}),
    );
    assert_eq!(saved.status(), 200, "{}", saved.into_string().unwrap());
    let model = send(
        "POST",
        base,
        &admin,
        "/api/v1/ai/models",
        json!({"provider": "anthropic", "kind": "text", "model": MODEL}),
    );
    assert!(model.status() < 300, "{}", model.into_string().unwrap());
    let harness = send(
        "PUT",
        base,
        &admin,
        "/api/v1/options/ai_harness",
        json!("sarathi"),
    );
    assert!(harness.status() < 300, "{}", harness.into_string().unwrap());

    let draft = json_body(send(
        "POST",
        base,
        &admin,
        "/api/v1/themes/drafts",
        json!({}),
    ))["id"]
        .as_i64()
        .unwrap();

    // 1. Plan and edit, then a finish with no look since the edit: sent
    //    back. A look, then the finish is accepted and the edit is offered.
    load(
        &script,
        vec![
            answer(None, &[plan_call("p1"), edit_call("e1")]),
            answer(Some("Done: the primary colour is red."), &[]),
            answer(None, &[look_call("l1")]),
            answer(Some("The primary colour is red now."), &[]),
        ],
    );
    let (status, reply) = ask(base, &admin, draft, "make the primary colour red");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(status, "ready", "{reply}");
    assert_eq!(reply["text"], "The primary colour is red now.", "{reply}");
    assert!(
        reply["proposal"].is_object(),
        "the edit is offered: {reply}"
    );
    assert_eq!(calls.len(), 4, "plan+edit, refused finish, look, finish");
    let tools = tool_names(&calls[0]);
    for t in ["plan", "edit", "look"] {
        assert!(tools.iter().any(|n| n == t), "{t} offered: {tools:?}");
    }
    assert_eq!(calls[0]["model"], MODEL, "the registry's model is called");
    // The refusal went back to the model as a tool-less user turn before
    // the look: the third request carries it.
    let refusal = calls[2]["messages"].to_string();
    assert!(
        refusal.contains("look"),
        "the refusal names the missing evidence: {refusal}"
    );
    usage_rows(db.pool(), 4).await; // one per call

    // 2. A model that never looks: its finish is sent back each time, the
    //    fourth refusal ends the run, and no finish is accepted on its word.
    load(
        &script,
        vec![
            answer(None, &[plan_call("p2"), edit_call("e2")]),
            answer(Some("Done."), &[]),
            answer(Some("Done, really."), &[]),
            answer(Some("Done, I promise."), &[]),
            answer(Some("Done, final answer."), &[]),
        ],
    );
    let (status, reply) = ask(base, &admin, draft, "make the primary colour red again");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(calls.len(), 5, "plan+edit and four refused finishes");
    // The run stopped, and says so: the last unproven "Done" is not the
    // answer. What the steps applied is still offered, as on Vyasa's loop.
    assert_eq!(status, "ready", "{reply}");
    assert_eq!(
        reply["text"],
        vyasa_ai::harness::sarathi::RAN_OUT_REPLY,
        "an unproven finish was passed on: {reply}"
    );
    usage_rows(db.pool(), 9).await;

    // 3. Back to `vyasa`: Vyasa's own loop answers the same request, with
    //    no `plan` tool and no gate.
    let harness = send(
        "PUT",
        base,
        &admin,
        "/api/v1/options/ai_harness",
        json!("vyasa"),
    );
    assert!(harness.status() < 300);
    load(
        &script,
        vec![
            vyasa_step("edit", &json!({"ops": red_ops()}), ""),
            vyasa_step("done", &json!({}), "Red it is."),
        ],
    );
    let (status, reply) = ask(base, &admin, draft, "make the primary colour red once more");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(status, "ready", "{reply}");
    assert_eq!(reply["text"], "Red it is.", "{reply}");
    assert_eq!(calls.len(), 2);
    assert_eq!(tool_names(&calls[0]), ["emit_result"]);
    assert!(!calls[0].to_string().contains("\"plan\""));
    usage_rows(db.pool(), 11).await;
}

/// Vyasa's own loop through the same path: the usage rows a site's
/// billing page reads are written on this harness too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn theme_studio_on_vyasa_writes_usage_rows() {
    let (url, script, bodies) = stub().await;
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys")
        .start();
    let base = server.base();
    let admin = login(base, "sarathi-admin@example.com");
    let saved = send(
        "PUT",
        base,
        &admin,
        "/api/v1/ai/providers/anthropic",
        json!({"api_key": "sk-ant-test-0000", "base_url": format!("{url}/v1")}),
    );
    assert_eq!(saved.status(), 200);
    let model = send(
        "POST",
        base,
        &admin,
        "/api/v1/ai/models",
        json!({"provider": "anthropic", "kind": "text", "model": MODEL}),
    );
    assert!(model.status() < 300);
    let draft = json_body(send(
        "POST",
        base,
        &admin,
        "/api/v1/themes/drafts",
        json!({}),
    ))["id"]
        .as_i64()
        .unwrap();
    load(
        &script,
        vec![
            vyasa_step("edit", &json!({"ops": red_ops()}), ""),
            vyasa_step("done", &json!({}), "Red it is."),
        ],
    );
    let (status, reply) = ask(base, &admin, draft, "make the primary colour red");
    assert_eq!(status, "ready", "{reply}");
    assert_eq!(bodies.lock().unwrap().len(), 2);
    usage_rows(db.pool(), 2).await;
}

/// The model ladder, Theme Studio's default: with a cheaper model in the
/// registry, it runs first; its result stands when it passes the site's
/// rules, and the default model runs from the unchanged draft when it
/// changed nothing without saying the request is met. `ai_ladder = false`
/// runs the default model alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn theme_studio_runs_the_cheaper_model_first_and_the_default_when_it_does_not_stand() {
    const STRONG: &str = "claude-strong-test";
    const CHEAP: &str = "claude-cheap-test";
    let (url, script, bodies) = stub().await;
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys")
        .start();
    let base = server.base();
    let admin = login(base, "sarathi-admin@example.com");
    let saved = send(
        "PUT",
        base,
        &admin,
        "/api/v1/ai/providers/anthropic",
        json!({"api_key": "sk-ant-test-0000", "base_url": format!("{url}/v1")}),
    );
    assert_eq!(saved.status(), 200);
    // The default model first, then a cheaper one.
    for (model, cost) in [(STRONG, 3.0), (CHEAP, 0.8)] {
        let r = send(
            "POST",
            base,
            &admin,
            "/api/v1/ai/models",
            json!({"provider": "anthropic", "kind": "text", "model": model,
                   "input_cost_per_mtok": cost, "output_cost_per_mtok": cost * 5.0}),
        );
        assert!(r.status() < 300, "{}", r.into_string().unwrap());
    }
    let harness = send(
        "PUT",
        base,
        &admin,
        "/api/v1/options/ai_harness",
        json!("sarathi"),
    );
    assert!(harness.status() < 300);
    let draft = json_body(send(
        "POST",
        base,
        &admin,
        "/api/v1/themes/drafts",
        json!({}),
    ))["id"]
        .as_i64()
        .unwrap();
    let models = |calls: &[Value]| -> Vec<String> {
        calls
            .iter()
            .map(|c| c["model"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let red = || {
        vec![
            answer(None, &[plan_call("p1"), edit_call("e1")]),
            answer(None, &[look_call("l1")]),
            answer(Some("The primary colour is red now."), &[]),
        ]
    };

    // 1. The cheap rung's edit passes the site's rules: it stands, and the
    //    default model is never called.
    load(&script, red());
    let (status, reply) = ask(base, &admin, draft, "make the primary colour red");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(status, "ready", "{reply}");
    assert!(reply["proposal"].is_object(), "{reply}");
    assert_eq!(models(&calls), [CHEAP, CHEAP, CHEAP]);
    usage_rows(db.pool(), 3).await;

    // 2. The cheap rung changes nothing and declines (any kind but
    //    `already_met`): the default model runs from the unchanged draft, and
    //    its edit is offered.
    let decline = (
        "n1",
        "no_change",
        json!({"kind": "declined", "reason": "Red would clash with the logo."}),
    );
    let mut answers = vec![
        answer(None, &[plan_call("p0"), decline, look_call("l0")]),
        answer(Some("I left the colour as it is."), &[]),
    ];
    answers.extend(red());
    load(&script, answers);
    let (status, reply) = ask(base, &admin, draft, "make the primary colour red, please");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(status, "ready", "{reply}");
    assert_eq!(reply["text"], "The primary colour is red now.", "{reply}");
    assert!(reply["proposal"].is_object(), "{reply}");
    assert_eq!(models(&calls), [CHEAP, CHEAP, STRONG, STRONG, STRONG]);
    // Both rungs are usage rows.
    usage_rows(db.pool(), 8).await;

    // 3. The option off: the default model alone.
    let off = send(
        "PUT",
        base,
        &admin,
        "/api/v1/options/ai_ladder",
        json!(false),
    );
    assert!(off.status() < 300, "{}", off.into_string().unwrap());
    load(&script, red());
    let (status, reply) = ask(base, &admin, draft, "make the primary colour red again");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(status, "ready", "{reply}");
    assert_eq!(models(&calls), [STRONG, STRONG, STRONG]);
    usage_rows(db.pool(), 11).await;
    // Anything but a boolean is refused.
    let bad = send(
        "PUT",
        base,
        &admin,
        "/api/v1/options/ai_ladder",
        json!("off"),
    );
    assert_eq!(bad.status(), 400, "{}", bad.into_string().unwrap());
}

/// When the cheap rung's failure opens the breaker of the model Sarathi had
/// selected, the default rung of the same run selects the next one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_rung_selects_again_after_the_cheap_rung_opens_a_breaker() {
    const FIRST: &str = "claude-first-down";
    const CHEAP: &str = "claude-cheap-down";
    const LAST: &str = "claude-last-up";
    let (url, script, bodies) = stub().await;
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys")
        .start();
    let base = server.base();
    let admin = login(base, "sarathi-admin@example.com");
    let saved = send(
        "PUT",
        base,
        &admin,
        "/api/v1/ai/providers/anthropic",
        json!({"api_key": "sk-ant-test-0000", "base_url": format!("{url}/v1")}),
    );
    assert_eq!(saved.status(), 200);
    for (model, cost) in [(FIRST, 3.0), (CHEAP, 0.8), (LAST, 5.0)] {
        let r = send(
            "POST",
            base,
            &admin,
            "/api/v1/ai/models",
            json!({"provider": "anthropic", "kind": "text", "model": model,
                   "input_cost_per_mtok": cost, "output_cost_per_mtok": cost * 5.0}),
        );
        assert!(r.status() < 300, "{}", r.into_string().unwrap());
    }
    for (path, value) in [
        ("/api/v1/options/ai_harness", json!("sarathi")),
        ("/api/v1/options/ai_ladder", json!(false)),
    ] {
        assert!(send("PUT", base, &admin, path, value).status() < 300);
    }
    let draft = json_body(send(
        "POST",
        base,
        &admin,
        "/api/v1/themes/drafts",
        json!({}),
    ))["id"]
        .as_i64()
        .unwrap();
    // One run: the models it called, and how it ended.
    let run = || {
        load(
            &script,
            vec![
                answer(None, &[plan_call("p1"), edit_call("e1")]),
                answer(None, &[look_call("l1")]),
                answer(Some("The primary colour is red now."), &[]),
            ],
        );
        let end = ask(base, &admin, draft, "make the primary colour red");
        let models = bodies
            .lock()
            .unwrap()
            .drain(..)
            .map(|c| c["model"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();
        (models, end)
    };

    // The first model's breaker opens; runs move to the second.
    DOWN.lock().unwrap().push(FIRST);
    assert!(
        (0..6).any(|_| run().0.iter().any(|m| m == CHEAP)),
        "runs never left the first model"
    );

    // Now the second is down too, and is the ladder's cheap rung. Its
    // breaker opens on the third failed send, and no send follows on it.
    // A send is three requests: the provider chain retries a 5xx.
    DOWN.lock().unwrap().push(CHEAP);
    assert!(
        send(
            "PUT",
            base,
            &admin,
            "/api/v1/options/ai_ladder",
            json!(true)
        )
        .status()
            < 300
    );
    let mut calls = Vec::new();
    let mut end = None;
    for _ in 0..4 {
        let (models, outcome) = run();
        calls.extend(models);
        if calls.iter().any(|m| m == LAST) {
            end = Some(outcome);
            break;
        }
    }
    let (status, reply) = end.unwrap_or_else(|| panic!("no run reached the last model: {calls:?}"));
    assert_eq!(status, "ready", "{reply}");
    assert_eq!(reply["text"], "The primary colour is red now.", "{reply}");
    assert!(reply["proposal"].is_object(), "{reply}");
    let before: Vec<&String> = calls.iter().take_while(|m| *m != LAST).collect();
    assert_eq!(before, [CHEAP; 3 * 3], "{calls:?}");
}

/// `POST /posts/{id}/compose` follows `ai_harness`: Vyasa's loop when the
/// option is unset, Sarathi (with its gate on `look`) when set, and the
/// same response shape from both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_page_composer_follows_ai_harness() {
    let (url, script, bodies) = stub().await;
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys")
        .start();
    let base = server.base();
    let admin = login(base, "sarathi-admin@example.com");
    let saved = send(
        "PUT",
        base,
        &admin,
        "/api/v1/ai/providers/anthropic",
        json!({"api_key": "sk-ant-test-0000", "base_url": format!("{url}/v1")}),
    );
    assert_eq!(saved.status(), 200);
    let model = send(
        "POST",
        base,
        &admin,
        "/api/v1/ai/models",
        json!({"provider": "anthropic", "kind": "text", "model": MODEL}),
    );
    assert!(model.status() < 300);
    let page = json_body(send(
        "POST",
        base,
        &admin,
        "/api/v1/posts",
        json!({
            "type": "page",
            "title": "Launch",
            "content": {
                "schema_version": 1,
                "blocks": [{"kind": "paragraph", "attrs": {"text": "Written by hand."}}]
            },
        }),
    ))["id"]
        .as_i64()
        .unwrap();
    let sections = json!([
        {"id": "lead", "kind": "hero", "settings": {"headline": "Ship today"}},
        {"id": "words", "kind": "content"}
    ]);
    let edit = json!({"sections": sections});
    let compose = |text: &str| {
        let r = send(
            "POST",
            base,
            &admin,
            &format!("/api/v1/posts/{page}/compose"),
            json!({"message": text}),
        );
        assert_eq!(r.status(), 200);
        json_body(r)
    };
    let check = |out: &Value, reply: &str| {
        assert_eq!(out["reply"], reply, "{out}");
        assert_eq!(out["sections"][0]["id"], "lead", "{out}");
        assert_eq!(out["sections"][1]["id"], "words", "{out}");
        assert!(out["warnings"].is_array(), "{out}");
        assert!(!out["steps"].as_array().unwrap().is_empty(), "{out}");
    };

    // 1. The option unset: Vyasa's loop.
    load(
        &script,
        vec![
            vyasa_step("edit", &edit, ""),
            vyasa_step("done", &json!({}), "Hero first."),
        ],
    );
    check(&compose("lead with a hero"), "Hero first.");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(tool_names(&calls[0]), ["emit_result"]);
    usage_rows_for(db.pool(), "page-designer", 2).await;

    // 2. `sarathi`: native tools, and a finish before a `look` is sent back.
    let harness = send(
        "PUT",
        base,
        &admin,
        "/api/v1/options/ai_harness",
        json!("sarathi"),
    );
    assert!(harness.status() < 300);
    load(
        &script,
        vec![
            answer(None, &[plan_call("p1"), ("e1", "edit", edit.clone())]),
            answer(Some("Done."), &[]),
            answer(None, &[("l1", "look", json!({}))]),
            answer(Some("Hero first."), &[]),
        ],
    );
    check(&compose("lead with a hero"), "Hero first.");
    let calls: Vec<Value> = bodies.lock().unwrap().drain(..).collect();
    assert_eq!(calls.len(), 4, "plan+edit, refused finish, look, finish");
    let tools = tool_names(&calls[0]);
    for t in ["plan", "inspect", "edit", "look"] {
        assert!(tools.iter().any(|n| n == t), "{t} offered: {tools:?}");
    }
    usage_rows_for(db.pool(), "page-designer", 6).await;
}
