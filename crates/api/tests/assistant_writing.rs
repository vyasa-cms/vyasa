//! The writing assistant through the server, with a local stand-in for the
//! model: a request becomes a job, the job an agent run, and the run a
//! proposal. The post itself is never written.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::stub::{answer, load, stub, vyasa_step, Script, MODEL};
use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

struct Site {
    db: TestDb,
    server: TestServer,
    admin: String,
    script: Script,
    calls: Arc<Mutex<Vec<Value>>>,
}

impl Site {
    /// A server with the assistant on or off and one registered model.
    async fn start(assistant: bool) -> Self {
        let (url, script, calls) = stub().await;
        let db = TestDb::new().await;
        let user = seed_user(db.pool(), Role::Admin).await;
        let server = TestServer::builder(common::BIN, &db)
            .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys")
            .env(
                "VYASA_CMS_ASSISTANT",
                if assistant { "true" } else { "false" },
            )
            .start();
        let admin = login_cookie(server.base(), &user.email, &user.password);
        let site = Self {
            db,
            server,
            admin,
            script,
            calls,
        };
        site.ok(
            "PUT",
            "/api/v1/ai/providers/anthropic",
            Some(json!({"api_key": "sk-ant-test-0000", "base_url": format!("{url}/v1")})),
        );
        site.ok(
            "POST",
            "/api/v1/ai/models",
            Some(json!({"provider": "anthropic", "kind": "text", "model": MODEL})),
        );
        site
    }

    fn send(&self, cookie: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let request =
            ureq::request(method, &format!("{}{path}", self.server.base())).set("Cookie", cookie);
        let response = match body {
            Some(body) => request.send_json(body),
            None => request.call(),
        };
        let response = match response {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(err) => panic!("{method} {path}: {err}"),
        };
        let status = response.status();
        (status, response.into_json().unwrap_or(Value::Null))
    }

    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.send(&self.admin, method, path, body);
        assert!(status < 300, "{method} {path}: {status} {value}");
        value
    }

    /// A post of three paragraphs.
    fn post(&self) -> i64 {
        let content =
            json!({"schema_version": 1, "blocks": [para("one"), para("two"), para("three")]});
        let post = self.ok(
            "POST",
            "/api/v1/posts",
            Some(json!({"title": "Bread", "content": content})),
        );
        post["id"].as_i64().unwrap()
    }

    fn content(&self, post: i64) -> Value {
        self.ok("GET", &format!("/api/v1/posts/{post}"), None)["content"].clone()
    }

    fn read_hash(&self, post: i64) -> String {
        let value = self.ok("GET", &format!("/api/v1/posts/{post}/assistant"), None);
        value["read_hash"].as_str().unwrap().to_owned()
    }

    fn ask(&self, cookie: &str, post: i64, read_hash: &str, start: usize) -> (u16, Value) {
        self.send(
            cookie,
            "POST",
            &format!("/api/v1/posts/{post}/assistant/writing"),
            Some(json!({
                "kind": "rewrite",
                "text": "Make it plainer.",
                "span": {"start": start, "len": 1},
                "read_hash": read_hash,
            })),
        )
    }

    /// Asks about the second paragraph and waits for the run to end.
    fn run(&self, post: i64) -> Value {
        let (status, queued) = self.ask(&self.admin, post, &self.read_hash(post), 1);
        assert_eq!(status, 202, "{queued}");
        let path = format!("/api/v1/posts/{post}/assistant/requests/{}", queued["id"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let request = self.ok("GET", &path, None);
            if request["status"] == "done" || request["status"] == "failed" {
                return request;
            }
            assert!(Instant::now() < deadline, "the run never ended: {request}");
            // Twice a second stays inside the reads a minute one address may make.
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// A request already stored, as `ask` leaves it or as a job holds it.
    async fn stored(&self, post: i64, asked_by: Option<i64>, status: &str) -> i64 {
        let input = json!({"kind": "rewrite", "text": "Plainer.", "span": {"start": 1, "len": 1}});
        sqlx::query_scalar(
            "INSERT INTO assistant_requests
                 (id, post_id, task_kind, input, read_hash, created_by, status, started_at)
             VALUES ($1, $2, 'writing', $3, $4, $5, $6,
                     CASE WHEN $6 = 'running' THEN now() END)
             RETURNING id",
        )
        .bind(vyasa_common::next_id_i64())
        .bind(post)
        .bind(input)
        .bind(self.read_hash(post))
        .bind(asked_by)
        .bind(status)
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    /// Hands the request to a worker and waits for the job to be done with.
    async fn deliver(&self, request: i64) {
        let payload = json!({ "request_id": request });
        let job = vyasa_jobs::queue::enqueue(self.db.pool(), "ai_writing", payload, None)
            .await
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status: String = sqlx::query_scalar("SELECT status::text FROM jobs WHERE id = $1")
                .bind(job)
                .fetch_one(self.db.pool())
                .await
                .unwrap();
            if status != "queued" && status != "running" {
                break;
            }
            assert!(Instant::now() < deadline, "the job was never run");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    async fn status(&self, request: i64) -> String {
        sqlx::query_scalar("SELECT status FROM assistant_requests WHERE id = $1")
            .bind(request)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    fn model_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
}

fn para(text: &str) -> Value {
    json!({"kind": "paragraph", "attrs": {"text": text}})
}

fn texts(content: &Value) -> Vec<&str> {
    content["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|block| block["attrs"]["text"].as_str().unwrap())
        .collect()
}

fn edit() -> Value {
    json!({"blocks": [para("two, plainer")], "summary": "Plainer."})
}

/// The proposal of a finished run holds the post with only the span changed,
/// and the post is as it was.
fn assert_proposed(site: &Site, post: i64, request: &Value, before: &Value) {
    assert_eq!(request["status"], "done", "{request}");
    let detail = site.ok(
        "GET",
        &format!("/api/v1/proposals/{}", request["proposal_id"]),
        None,
    );
    let proposal = &detail["proposal"];
    assert_eq!(proposal["task_kind"], "writing");
    assert_eq!(proposal["summary"], "Plainer.");
    assert_eq!(proposal["status"], "pending");
    assert_eq!(
        texts(&proposal["change"]["content"]),
        ["one", "two, plainer", "three"]
    );
    assert!(proposal["change"].get("title").is_none(), "{proposal}");
    assert_eq!(&site.content(post), before, "the post was written");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_becomes_a_proposal_and_writes_nothing() {
    let site = Site::start(true).await;
    let post = site.post();
    let before = site.content(post);
    load(
        &site.script,
        vec![
            vyasa_step("replace_span", &edit(), ""),
            vyasa_step("done", &json!({}), "Done."),
        ],
    );
    let request = site.run(post);
    assert_proposed(&site, post, &request, &before);
    assert_eq!(site.model_calls(), 2);
    // The log rows are written beside the run, so they may land after it.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let logged: i64 =
            sqlx::query_scalar("SELECT count(*) FROM ai_logs WHERE purpose = 'writing'")
                .fetch_one(site.db.pool())
                .await
                .unwrap();
        if logged == 2 {
            break;
        }
        assert!(Instant::now() < deadline, "{logged} of 2 calls logged");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_run_follows_the_sites_harness_option() {
    let site = Site::start(true).await;
    site.ok("PUT", "/api/v1/options/ai_harness", Some(json!("sarathi")));
    let post = site.post();
    let before = site.content(post);
    load(
        &site.script,
        vec![
            answer(None, &[("t1", "replace_span", edit())]),
            answer(Some("Done."), &[]),
        ],
    );
    let request = site.run(post);
    assert_proposed(&site, post, &request, &before);
    // Sarathi offers the tools themselves; Vyasa's loop offers one envelope.
    let first = site.calls.lock().unwrap()[0].clone();
    let tools: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(tools.contains(&"replace_span"), "{tools:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_no_change_answer_makes_no_proposal() {
    let site = Site::start(true).await;
    let post = site.post();
    load(
        &site.script,
        vec![
            vyasa_step("no_change", &json!({"reason": "It is plain already."}), ""),
            vyasa_step("done", &json!({}), "Nothing to do."),
        ],
    );
    let request = site.run(post);
    assert_eq!(request["status"], "done", "{request}");
    assert_eq!(request["proposal_id"], Value::Null);
    assert_eq!(request["note"], "It is plain already.");
    assert_eq!(site.count("content_proposals").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_read_hash_makes_no_model_call() {
    let site = Site::start(true).await;
    let post = site.post();
    let read = site.read_hash(post);
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{post}"),
        Some(json!({"title": "Flat bread"})),
    );
    let (status, body) = site.ask(&site.admin, post, &read, 1);
    assert_eq!(status, 409, "{body}");
    assert_eq!(site.model_calls(), 0);
    assert_eq!(site.count("assistant_requests").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_delivery_leaves_a_running_request_alone() {
    let site = Site::start(true).await;
    let post = site.post();
    let request = site.stored(post, None, "running").await;
    site.deliver(request).await;
    assert_eq!(site.status(request).await, "running");
    assert_eq!(site.model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_has_one_request_at_a_time_until_it_is_abandoned() {
    let site = Site::start(true).await;
    let post = site.post();
    let first = site.stored(post, None, "running").await;
    let (status, body) = site.ask(&site.admin, post, &site.read_hash(post), 1);
    assert_eq!(status, 409, "{body}");
    assert_eq!(site.count("assistant_requests").await, 1);

    sqlx::query("UPDATE assistant_requests SET started_at = now() - interval '1 hour'")
        .execute(site.db.pool())
        .await
        .unwrap();
    let ended = site.ok(
        "GET",
        &format!("/api/v1/posts/{post}/assistant/requests/{first}"),
        None,
    );
    assert_eq!(ended["status"], "failed", "{ended}");
    load(
        &site.script,
        vec![
            vyasa_step("no_change", &json!({"reason": "Plain already."}), ""),
            vyasa_step("done", &json!({}), "Nothing to do."),
        ],
    );
    assert_eq!(site.run(post)["status"], "done");
}

#[tokio::test(flavor = "multi_thread")]
async fn someone_who_lost_the_right_to_edit_gets_no_run() {
    let site = Site::start(true).await;
    let post = site.post();
    let author = seed_user(site.db.pool(), Role::Author).await;
    let request = site.stored(post, Some(author.id), "queued").await;
    site.deliver(request).await;
    assert_eq!(site.status(request).await, "failed");
    assert_eq!(site.model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn someone_suspended_gets_no_run() {
    let site = Site::start(true).await;
    let post = site.post();
    let editor = seed_user(site.db.pool(), Role::Editor).await;
    sqlx::query("UPDATE users SET suspended_at = now() WHERE id = $1")
        .bind(editor.id)
        .execute(site.db.pool())
        .await
        .unwrap();
    let request = site.stored(post, Some(editor.id), "queued").await;
    site.deliver(request).await;
    assert_eq!(site.status(request).await, "failed");
    assert_eq!(site.model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_still_waiting_in_the_queue_is_not_ended_by_a_poll() {
    let site = Site::start(true).await;
    let post = site.post();
    let request = site.stored(post, None, "queued").await;
    let poll = format!("/api/v1/posts/{post}/assistant/requests/{request}");
    for (age, status) in [("1 hour", "queued"), ("2 days", "failed")] {
        sqlx::query("UPDATE assistant_requests SET created_at = now() - $1::interval")
            .bind(age)
            .execute(site.db.pool())
            .await
            .unwrap();
        let seen = site.ok("GET", &poll, None);
        assert_eq!(seen["status"], status, "{age}: {seen}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_span_outside_the_post_is_refused_before_any_model_call() {
    let site = Site::start(true).await;
    let post = site.post();
    let (status, body) = site.ask(&site.admin, post, &site.read_hash(post), 3);
    assert_eq!(status, 400, "{body}");
    assert_eq!(site.model_calls(), 0);
    assert_eq!(site.count("assistant_requests").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn someone_who_may_not_edit_the_post_cannot_ask() {
    let site = Site::start(true).await;
    let post = site.post();
    let read = site.read_hash(post);
    let author = seed_user(site.db.pool(), Role::Author).await;
    let author = login_cookie(site.server.base(), &author.email, &author.password);
    let (status, body) = site.ask(&author, post, &read, 1);
    assert_eq!(status, 403, "{body}");
    for path in ["assistant", "assistant/requests/1"] {
        let (status, body) = site.send(
            &author,
            "GET",
            &format!("/api/v1/posts/{post}/{path}"),
            None,
        );
        assert_eq!(status, 403, "{path}: {body}");
    }
    assert_eq!(site.model_calls(), 0);
    assert_eq!(site.count("assistant_requests").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_route_is_404_with_the_flag_off() {
    let site = Site::start(false).await;
    let post = site.post();
    for path in ["assistant", "assistant/requests/1"] {
        let (status, body) = site.send(
            &site.admin,
            "GET",
            &format!("/api/v1/posts/{post}/{path}"),
            None,
        );
        assert_eq!(status, 404, "{path}: {body}");
    }
    let (status, body) = site.ask(&site.admin, post, "anything", 1);
    assert_eq!(status, 404, "{body}");
    assert_eq!(site.count("assistant_requests").await, 0);
}
