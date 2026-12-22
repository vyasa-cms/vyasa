//! The search assistant through the server, with a local stand-in for the
//! model: a request becomes a job, the job an agent run, and the run a
//! proposal that a person accepts.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::stub::{load, stub, vyasa_step, Script, MODEL};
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

    /// A post of one paragraph, made by the holder of `cookie`.
    fn post_by(&self, cookie: &str, title: &str, status: &str, text: &str) -> i64 {
        let content = json!({"schema_version": 1, "blocks": [para(text)]});
        let (code, post) = self.send(
            cookie,
            "POST",
            "/api/v1/posts",
            Some(json!({"title": title, "content": content, "status": status})),
        );
        assert!(code < 300, "{code} {post}");
        post["id"].as_i64().unwrap()
    }

    fn post(&self, title: &str, status: &str, text: &str) -> i64 {
        self.post_by(&self.admin, title, status, text)
    }

    fn get(&self, post: i64) -> Value {
        self.ok("GET", &format!("/api/v1/posts/{post}"), None)
    }

    fn read_hash(&self, cookie: &str, post: i64) -> String {
        let (status, value) = self.send(
            cookie,
            "GET",
            &format!("/api/v1/posts/{post}/assistant"),
            None,
        );
        assert_eq!(status, 200, "{value}");
        value["read_hash"].as_str().unwrap().to_owned()
    }

    fn ask(&self, cookie: &str, post: i64, read_hash: &str) -> (u16, Value) {
        self.send(
            cookie,
            "POST",
            &format!("/api/v1/posts/{post}/assistant/seo"),
            Some(json!({"read_hash": read_hash})),
        )
    }

    /// Asks about a post and waits for the run to end.
    fn run_as(&self, cookie: &str, post: i64) -> Value {
        let (status, queued) = self.ask(cookie, post, &self.read_hash(cookie, post));
        assert_eq!(status, 202, "{queued}");
        let path = format!("/api/v1/posts/{post}/assistant/requests/{}", queued["id"]);
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let (status, request) = self.send(cookie, "GET", &path, None);
            assert_eq!(status, 200, "{request}");
            if request["status"] == "done" || request["status"] == "failed" {
                return request;
            }
            assert!(Instant::now() < deadline, "the run never ended: {request}");
            // Twice a second stays inside the reads a minute one address may make.
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn accept(&self, proposal: &Value) -> (u16, Value) {
        self.send(
            &self.admin,
            "POST",
            &format!("/api/v1/proposals/{proposal}/accept"),
            None,
        )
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

const BODY: &str = "Our <strong>sourdough starter</strong> takes a week.";

/// A run that links the words to `target` and sets the search title.
fn repairs(target: i64) -> Vec<String> {
    vec![
        vyasa_step(
            "add_link",
            &json!({"block": 0, "words": "sourdough starter", "post_id": target}),
            "",
        ),
        vyasa_step(
            "set_search_fields",
            &json!({"title": "Baking bread at home"}),
            "",
        ),
        vyasa_step("done", &json!({}), "Done."),
    ]
}

/// A published post about starters, and a published post that mentions one.
fn pair(site: &Site) -> (i64, i64) {
    let target = site.post("Starters", "published", "How to keep one.");
    let post = site.post("Bread", "published", BODY);
    (target, post)
}

fn text_of(post: &Value) -> &str {
    post["content"]["blocks"][0]["attrs"]["text"]
        .as_str()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_proposes_repairs_and_accepting_applies_them() {
    let site = Site::start(true).await;
    let (target, post) = pair(&site);
    let before = site.get(post);
    load(&site.script, repairs(target));
    let request = site.run_as(&site.admin, post);
    assert_eq!(request["status"], "done", "{request}");
    let proposal = &request["proposal_id"];
    let detail = site.ok("GET", &format!("/api/v1/proposals/{proposal}"), None);
    assert_eq!(detail["proposal"]["task_kind"], "seo", "{detail}");
    assert_eq!(
        site.get(post)["content"],
        before["content"],
        "written early"
    );

    let (status, body) = site.accept(proposal);
    assert_eq!(status, 200, "{body}");
    let after = site.get(post);
    assert!(text_of(&after).contains("<a href="), "{after}");
    assert!(text_of(&after).contains("sourdough starter"), "{after}");
    assert_eq!(after["meta"]["seo_title"], "Baking bread at home");
    assert_eq!(after["title"], "Bread");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_unpublished_before_accept_is_not_linked() {
    let site = Site::start(true).await;
    let (target, post) = pair(&site);
    load(&site.script, repairs(target));
    let request = site.run_as(&site.admin, post);
    assert_eq!(request["status"], "done", "{request}");
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{target}"),
        Some(json!({"status": "draft"})),
    );
    let (status, body) = site.accept(&request["proposal_id"]);
    assert_eq!(status, 409, "{body}");
    assert_eq!(text_of(&site.get(post)), BODY);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drafts_title_is_not_shown_to_someone_who_may_not_read_it() {
    let site = Site::start(true).await;
    site.post("Secret merger plan", "draft", "Not yet.");
    let author = seed_user(site.db.pool(), Role::Author).await;
    let author = login_cookie(site.server.base(), &author.email, &author.password);
    let post = site.post_by(&author, "Bread", "draft", BODY);
    load(
        &site.script,
        vec![
            vyasa_step("no_change", &json!({"reason": "It is fine."}), ""),
            vyasa_step("done", &json!({}), "Done."),
        ],
    );
    let request = site.run_as(&author, post);
    assert_eq!(request["note"], "It is fine.", "{request}");
    let sent = serde_json::to_string(&*site.calls.lock().unwrap()).unwrap();
    assert!(sent.contains("sourdough starter"));
    assert!(!sent.contains("Secret merger plan"), "a draft was named");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_read_hash_makes_no_model_call() {
    let site = Site::start(true).await;
    let post = site.post("Bread", "draft", BODY);
    let read = site.read_hash(&site.admin, post);
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{post}"),
        Some(json!({"title": "Flat bread"})),
    );
    let (status, body) = site.ask(&site.admin, post, &read);
    assert_eq!(status, 409, "{body}");
    assert_eq!(site.model_calls(), 0);
    assert_eq!(site.count("assistant_requests").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_route_is_404_with_the_flag_off() {
    let site = Site::start(false).await;
    let post = site.post("Bread", "draft", BODY);
    let (status, body) = site.ask(&site.admin, post, "anything");
    assert_eq!(status, 404, "{body}");
    assert_eq!(site.count("assistant_requests").await, 0);
}
