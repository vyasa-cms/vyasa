//! A server with the content assistant on and a stand-in model, for tests
//! that take a request from its route to its end.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

use super::stub::{stub, Script, MODEL};
use super::{login_cookie, seed_user};

/// A server with the stand-in model, and one task's route to ask on.
pub struct Site {
    pub db: TestDb,
    pub server: TestServer,
    pub admin: String,
    pub script: Script,
    pub calls: Arc<Mutex<Vec<Value>>>,
    task: &'static str,
}

impl Site {
    /// A server with the assistant on or off and one registered model.
    pub async fn start(assistant: bool, task: &'static str) -> Self {
        let (url, script, calls) = stub().await;
        let db = TestDb::new().await;
        let user = seed_user(db.pool(), Role::Admin).await;
        let server = TestServer::builder(super::BIN, &db)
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
            task,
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

    pub fn send(
        &self,
        cookie: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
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

    pub fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.send(&self.admin, method, path, body);
        assert!(status < 300, "{method} {path}: {status} {value}");
        value
    }

    pub fn post_of(&self, blocks: &Value) -> i64 {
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
    pub fn post(&self) -> i64 {
        self.post_of(&json!([
            para(
                "Heat the oven to 230 degrees. Bake the loaf in a covered pot for 35 minutes, \
                 then for 10 minutes without the lid."
            ),
            para("Let the bread cool on a rack for 2 hours before you cut it."),
            para("Keep it in a paper bag for 3 days, or freeze it in slices."),
        ]))
    }

    pub fn read(&self, post: i64) -> Value {
        self.ok("GET", &format!("/api/v1/posts/{post}"), None)
    }

    pub fn read_hash(&self, post: i64) -> String {
        let value = self.ok("GET", &format!("/api/v1/posts/{post}/assistant"), None);
        value["read_hash"].as_str().unwrap().to_owned()
    }

    pub fn ask(&self, cookie: &str, post: i64, read_hash: &str) -> (u16, Value) {
        self.send(
            cookie,
            "POST",
            &format!("/api/v1/posts/{post}/assistant/{}", self.task),
            Some(json!({"read_hash": read_hash})),
        )
    }

    /// Asks for a run and gives the address of the request.
    pub fn queue(&self, post: i64) -> String {
        let (status, queued) = self.ask(&self.admin, post, &self.read_hash(post));
        assert_eq!(status, 202, "{queued}");
        format!("/api/v1/posts/{post}/assistant/requests/{}", queued["id"])
    }

    /// Asks and waits for the run to end.
    pub fn run(&self, post: i64) -> Value {
        self.ended(&self.queue(post))
    }

    /// Waits for a queued request to end.
    pub fn ended(&self, path: &str) -> Value {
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
    pub async fn stored(&self, post: i64, kind: &str, asked_by: Option<i64>, status: &str) -> i64 {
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
    pub async fn deliver(&self, job_kind: &str, request: i64) {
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

    pub async fn status(&self, request: i64) -> String {
        sqlx::query_scalar("SELECT status FROM assistant_requests WHERE id = $1")
            .bind(request)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    pub fn model_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    pub async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }
}

pub fn para(text: &str) -> Value {
    json!({"kind": "paragraph", "attrs": {"text": text}})
}
