//! The answer-engine assistant through the server, with a local stand-in
//! for the model: a request becomes a job, the job an agent run, and the
//! run a proposal with its sources. The post itself is never written.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::stub::{answer, load, stub, vyasa_step, Script, MODEL};
use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

const ANSWER: &str = "Bake the loaf at 230 degrees for 35 minutes in a covered pot, then take \
the lid off and bake it for 10 minutes more so that the crust turns dark brown and the inside \
stays soft, and let it cool on a rack before you cut the first slice.";
const LINE: &str = "How to bake a loaf in a covered pot: oven heat, time, resting and storage.";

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

    fn post_of(&self, blocks: &Value) -> i64 {
        let post = self.ok(
            "POST",
            "/api/v1/posts",
            Some(json!({
                "title": "How long to bake a loaf of bread",
                "content": {"schema_version": 1, "blocks": blocks},
            })),
        );
        let id = post["id"].as_i64().unwrap();
        // Creating a post takes no meta; an update does.
        self.ok(
            "PUT",
            &format!("/api/v1/posts/{id}"),
            Some(json!({"meta": {"seo_title": "Bread"}})),
        );
        id
    }

    /// A post of three paragraphs with a meta field of its own.
    fn post(&self) -> i64 {
        self.post_of(&json!([
            para(
                "Heat the oven to 230 degrees. Bake the loaf in a covered pot for 35 minutes, \
                 then for 10 minutes without the lid."
            ),
            para("Let the bread cool on a rack for 2 hours before you cut it."),
            para("Keep it in a paper bag for 3 days, or freeze it in slices."),
        ]))
    }

    fn read(&self, post: i64) -> Value {
        self.ok("GET", &format!("/api/v1/posts/{post}"), None)
    }

    fn read_hash(&self, post: i64) -> String {
        let value = self.ok("GET", &format!("/api/v1/posts/{post}/assistant"), None);
        value["read_hash"].as_str().unwrap().to_owned()
    }

    fn ask(&self, cookie: &str, post: i64, read_hash: &str) -> (u16, Value) {
        self.send(
            cookie,
            "POST",
            &format!("/api/v1/posts/{post}/assistant/aeo"),
            Some(json!({"read_hash": read_hash})),
        )
    }

    /// Asks for a run and gives the address of the request.
    fn queue(&self, post: i64) -> String {
        let (status, queued) = self.ask(&self.admin, post, &self.read_hash(post));
        assert_eq!(status, 202, "{queued}");
        format!("/api/v1/posts/{post}/assistant/requests/{}", queued["id"])
    }

    /// Asks and waits for the run to end.
    fn run(&self, post: i64) -> Value {
        self.ended(&self.queue(post))
    }

    /// Waits for a queued request to end.
    fn ended(&self, path: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let request = self.ok("GET", path, None);
            if request["status"] == "done" || request["status"] == "failed" {
                return request;
            }
            assert!(Instant::now() < deadline, "the run never ended: {request}");
            // Twice a second stays inside the reads a minute one address may make.
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// A request already stored, as `ask` leaves it or as a job holds it.
    async fn stored(&self, post: i64, kind: &str, asked_by: Option<i64>, status: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO assistant_requests
                 (id, post_id, task_kind, input, read_hash, created_by, status, started_at)
             VALUES ($1, $2, $3, '{\"text\": null}', $4, $5, $6,
                     CASE WHEN $6 = 'running' THEN now() END)
             RETURNING id",
        )
        .bind(vyasa_common::next_id_i64())
        .bind(post)
        .bind(kind)
        .bind(self.read_hash(post))
        .bind(asked_by)
        .bind(status)
        .fetch_one(self.db.pool())
        .await
        .unwrap()
    }

    /// Hands the request to a worker and waits for the job to be done with.
    async fn deliver(&self, job_kind: &str, request: i64) {
        let payload = json!({ "request_id": request });
        let job = vyasa_jobs::queue::enqueue(self.db.pool(), job_kind, payload, None)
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

/// The calls of a run that writes the answer and the line and leaves the
/// questions.
fn steps() -> [(&'static str, Value); 3] {
    [
        ("set_answer", json!({"text": ANSWER, "blocks": [1, 2]})),
        ("set_llms_text", json!({"text": LINE, "blocks": [1, 3]})),
        (
            "leave",
            json!({"part": "faq", "case": "not_in_post", "reason": "The post is short."}),
        ),
    ]
}

/// The proposal holds the post with the new parts, the request names their
/// sources, and the post is as it was.
fn assert_proposed(site: &Site, post: i64, request: &Value, before: &Value) {
    assert_eq!(request["status"], "done", "{request}");
    assert_eq!(request["note"], Value::Null, "{request}");
    let result = &request["result"];
    assert_eq!(result["answer"], json!({"text": ANSWER, "blocks": [1, 2]}));
    assert_eq!(
        result["entry_text"],
        json!({"text": LINE, "blocks": [1, 3]})
    );
    assert_eq!(result["questions"], json!([]));
    let left = result["left"].as_array().unwrap();
    assert_eq!(left.len(), 1, "{result}");
    assert!(left[0].as_str().unwrap().contains("The post is short."));

    let detail = site.ok(
        "GET",
        &format!("/api/v1/proposals/{}", request["proposal_id"]),
        None,
    );
    let proposal = &detail["proposal"];
    assert_eq!(proposal["task_kind"], "aeo");
    assert_eq!(proposal["status"], "pending");
    assert_eq!(
        proposal["summary"],
        "For answer engines: a direct answer, a line for llms.txt"
    );
    let change = proposal["change"].as_object().unwrap();
    assert_eq!(change.len(), 2, "{proposal}");
    let blocks = change["content"]["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[0]["attrs"]["text"], ANSWER);
    assert_eq!(change["meta"]["llms_text"], LINE);
    assert_eq!(change["meta"]["seo_title"], "Bread", "another key was lost");
    let after = site.read(post);
    for field in ["content", "meta"] {
        assert_eq!(after[field], before[field], "the post was written");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_becomes_a_proposal_with_its_sources_and_writes_nothing() {
    let site = Site::start(true).await;
    let post = site.post();
    let before = site.read(post);
    let mut answers: Vec<String> = steps()
        .iter()
        .map(|(tool, input)| vyasa_step(tool, input, ""))
        .collect();
    answers.push(vyasa_step("done", &json!({}), "Done."));
    load(&site.script, answers);
    let request = site.run(post);
    assert_proposed(&site, post, &request, &before);

    let accepted = site.ok(
        "POST",
        &format!("/api/v1/proposals/{}/accept", request["proposal_id"]),
        None,
    );
    let after = site.read(post);
    assert_eq!(after["meta"]["llms_text"], LINE, "{accepted}");
    assert_eq!(after["meta"]["seo_title"], "Bread");
    assert_eq!(after["content"]["blocks"].as_array().unwrap().len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn questions_become_a_group_at_the_end_of_the_post() {
    let site = Site::start(true).await;
    let post = site.post();
    let asked = [
        (
            "How hot should the oven be?",
            "Heat the oven to 230 degrees before you put the loaf in.",
            1,
        ),
        (
            "How long should the bread cool?",
            "Let the bread cool on a rack for 2 hours before you cut it.",
            2,
        ),
        (
            "How long does the bread keep?",
            "Keep it in a paper bag for 3 days, or freeze it in slices.",
            3,
        ),
    ];
    let mut answers: Vec<String> = asked
        .iter()
        .map(|(question, answer, block)| {
            let input = json!({"question": question, "answer": answer, "block": block});
            vyasa_step("add_question", &input, "")
        })
        .collect();
    let leave =
        json!({"part": "answer", "case": "already_there", "reason": "The first block answers."});
    answers.push(vyasa_step("leave", &leave, ""));
    answers.push(vyasa_step("done", &json!({}), "Done."));
    load(&site.script, answers);
    let request = site.run(post);
    assert_eq!(request["status"], "done", "{request}");
    let sources: Vec<Value> = asked
        .iter()
        .map(|(q, a, block)| json!({"question": q, "answer": a, "block": block}))
        .collect();
    assert_eq!(request["result"]["questions"], json!(sources), "{request}");
    assert_eq!(request["result"]["answer"], Value::Null);

    let path = format!("/api/v1/proposals/{}", request["proposal_id"]);
    let detail = site.ok("GET", &path, None);
    let change = detail["proposal"]["change"].as_object().unwrap();
    assert_eq!(
        change.keys().collect::<Vec<_>>(),
        ["content"],
        "a field the run did not touch was proposed"
    );
    site.ok("POST", &format!("{path}/accept"), None);
    let after = site.read(post);
    let blocks = after["content"]["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 4);
    assert_eq!(blocks[3]["attrs"]["role"], "faq");
    // The heading, then one block for each question.
    assert_eq!(blocks[3]["children"].as_array().unwrap().len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_run_follows_the_sites_harness_option() {
    let site = Site::start(true).await;
    site.ok("PUT", "/api/v1/options/ai_harness", Some(json!("sarathi")));
    let post = site.post();
    let before = site.read(post);
    let calls: Vec<(&str, &str, Value)> = ["t1", "t2", "t3"]
        .into_iter()
        .zip(steps())
        .map(|(id, (tool, input))| (id, tool, input))
        .collect();
    load(
        &site.script,
        vec![answer(None, &calls), answer(Some("Done."), &[])],
    );
    let request = site.run(post);
    assert_proposed(&site, post, &request, &before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_post_that_does_not_answer_its_title_gets_the_reason_and_no_proposal() {
    let site = Site::start(true).await;
    let post = site.post();
    let mut answers: Vec<String> = ["answer", "faq", "llms_text"]
        .into_iter()
        .map(|part| {
            let input = json!({
                "part": part, "case": "not_in_post", "reason": "It never says how long.",
            });
            vyasa_step("leave", &input, "")
        })
        .collect();
    answers.push(vyasa_step("done", &json!({}), "Nothing to write."));
    load(&site.script, answers);
    let request = site.run(post);
    assert_eq!(request["status"], "done", "{request}");
    assert_eq!(request["proposal_id"], Value::Null);
    let note = request["note"].as_str().unwrap();
    assert!(note.contains("It never says how long."), "{note}");
    assert_eq!(site.count("content_proposals").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_no_run_could_answer_is_refused_before_any_model_call() {
    let site = Site::start(true).await;
    let empty = site.post_of(&json!([para(" ")]));
    let (status, body) = site.ask(&site.admin, empty, &site.read_hash(empty));
    assert_eq!(status, 400, "{body}");

    let post = site.post();
    let read = site.read_hash(post);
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
async fn a_page_changed_during_the_run_gets_no_proposal() {
    let site = Site::start(true).await;
    let post = site.post();
    let mut answers: Vec<String> = steps()
        .iter()
        .map(|(tool, input)| vyasa_step(tool, input, ""))
        .collect();
    answers.push(vyasa_step("done", &json!({}), "Done."));
    load(&site.script, answers);
    // The stand-in reads its script under this lock, so the first answer
    // waits until the post has changed.
    let held = site.script.lock().unwrap();
    let path = site.queue(post);
    let deadline = Instant::now() + Duration::from_secs(60);
    while site.model_calls() == 0 {
        assert!(Instant::now() < deadline, "the run never called the model");
        std::thread::sleep(Duration::from_millis(100));
    }
    site.ok(
        "PUT",
        &format!("/api/v1/posts/{post}"),
        Some(json!({"title": "Flat bread"})),
    );
    drop(held);
    let request = site.ended(&path);
    assert_eq!(request["status"], "failed", "{request}");
    assert_eq!(request["proposal_id"], Value::Null);
    assert_eq!(site.count("content_proposals").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_running_request_holds_the_post_and_a_second_delivery_changes_nothing() {
    let site = Site::start(true).await;
    let post = site.post();
    let request = site.stored(post, "aeo", None, "running").await;
    site.deliver("ai_aeo", request).await;
    assert_eq!(site.status(request).await, "running");
    let (status, body) = site.ask(&site.admin, post, &site.read_hash(post));
    assert_eq!(status, 409, "{body}");
    assert_eq!(site.count("assistant_requests").await, 1);
    assert_eq!(site.model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_delivered_twice_at_once_runs_once() {
    let site = Site::start(true).await;
    let post = site.post();
    let mut answers: Vec<String> = steps()
        .iter()
        .map(|(tool, input)| vyasa_step(tool, input, ""))
        .collect();
    answers.push(vyasa_step("done", &json!({}), "Done."));
    let expected = answers.len();
    load(&site.script, answers);
    let asker = seed_user(site.db.pool(), Role::Admin).await;
    let request = site.stored(post, "aeo", Some(asker.id), "queued").await;
    tokio::join!(
        site.deliver("ai_aeo", request),
        site.deliver("ai_aeo", request)
    );
    assert_eq!(site.status(request).await, "done");
    assert_eq!(site.model_calls(), expected);
    assert_eq!(site.count("content_proposals").await, 1);
}

/// Also shows that both kinds of job reach their own assistant.
#[tokio::test(flavor = "multi_thread")]
async fn someone_who_lost_the_right_to_edit_gets_no_run() {
    let site = Site::start(true).await;
    let author = seed_user(site.db.pool(), Role::Author).await;
    for kind in ["aeo", "seo"] {
        let post = site.post();
        let request = site.stored(post, kind, Some(author.id), "queued").await;
        site.deliver(&format!("ai_{kind}"), request).await;
        assert_eq!(site.status(request).await, "failed", "{kind}");
    }
    assert_eq!(site.model_calls(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn someone_who_may_not_edit_the_post_cannot_ask() {
    let site = Site::start(true).await;
    let post = site.post();
    let read = site.read_hash(post);
    let author = seed_user(site.db.pool(), Role::Author).await;
    let author = login_cookie(site.server.base(), &author.email, &author.password);
    let (status, body) = site.ask(&author, post, &read);
    assert_eq!(status, 403, "{body}");
    assert_eq!(site.count("assistant_requests").await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_route_is_404_with_the_flag_off() {
    let site = Site::start(false).await;
    let post = site.post();
    let (status, body) = site.ask(&site.admin, post, "anything");
    assert_eq!(status, 404, "{body}");
    assert_eq!(site.count("assistant_requests").await, 0);
}
