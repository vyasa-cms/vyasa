//! Content freshness through the server: the facts sheet is an option, and a
//! run ends in a proposal. The post is written only when it is accepted.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

struct Site {
    server: TestServer,
    admin: String,
    db: TestDb,
}

impl Site {
    async fn start(on: bool) -> Self {
        let db = TestDb::new().await;
        let user = seed_user(db.pool(), Role::Admin).await;
        let server = TestServer::builder(common::BIN, &db)
            .env("VYASA_CMS_FRESHNESS", if on { "true" } else { "false" })
            .start();
        let admin = login_cookie(server.base(), &user.email, &user.password);
        Self { server, admin, db }
    }

    /// Signs in a new user and makes later requests theirs.
    async fn sign_in(&mut self, role: Role) {
        let user = seed_user(self.db.pool(), role).await;
        self.admin = login_cookie(self.server.base(), &user.email, &user.password);
    }

    fn send(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let request = ureq::request(method, &format!("{}{path}", self.server.base()))
            .set("Cookie", &self.admin);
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
        let (status, value) = self.send(method, path, body);
        assert!(status < 300, "{method} {path}: {status} {value}");
        value
    }

    fn post(&self) -> i64 {
        let content = json!({"schema_version": 1, "blocks": [
            {"kind": "paragraph", "attrs": {"text": "Install Lumen app v2.4 first."}},
        ]});
        let post = self.ok(
            "POST",
            "/api/v1/posts",
            Some(json!({"title": "Setup", "content": content})),
        );
        post["id"].as_i64().unwrap()
    }

    fn text(&self, post: i64) -> Value {
        let post = self.ok("GET", &format!("/api/v1/posts/{post}"), None);
        post["content"]["blocks"][0]["attrs"]["text"].clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_outdated_value_becomes_a_proposal_that_cites_the_sheet() {
    let site = Site::start(true).await;
    let post = site.post();
    let path = format!("/api/v1/posts/{post}/freshness");

    let empty = site.ok("POST", &path, None);
    assert_eq!(empty["facts"], 0, "{empty}");
    assert_eq!(empty["proposal_id"], Value::Null, "{empty}");

    let sheet = json!([{"id": "app", "kind": "version", "subject": "Lumen app",
        "current": "2.6", "source": "https://example.org/releases", "checked": "2026-12-01"}]);
    site.ok("PUT", "/api/v1/options/facts_sheet", Some(sheet));

    let found = site.ok("POST", &path, None);
    assert_eq!(found["edits"][0]["replace"], "v2.6", "{found}");
    assert_eq!(found["edits"][0]["checked"], "2026-12-01", "{found}");
    assert_eq!(site.text(post), "Install Lumen app v2.4 first.");

    let id = &found["proposal_id"];
    site.ok("POST", &format!("/api/v1/proposals/{id}/accept"), None);
    assert_eq!(site.text(post), "Install Lumen app v2.6 first.");
}

fn sheet() -> Value {
    json!([{"id": "app", "kind": "version", "subject": "Lumen app",
        "current": "2.6", "source": "https://example.org/releases", "checked": "2026-12-01"}])
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_run_returns_the_waiting_proposal_and_a_later_edit_stales_it() {
    let site = Site::start(true).await;
    let post = site.post();
    let path = format!("/api/v1/posts/{post}/freshness");
    site.ok("PUT", "/api/v1/options/facts_sheet", Some(sheet()));

    let first = site.ok("POST", &path, None);
    let again = site.ok("POST", &path, None);
    assert_eq!(first["proposal_id"], again["proposal_id"], "{again}");

    site.ok(
        "PUT",
        &format!("/api/v1/posts/{post}"),
        Some(json!({"title": "Setup, revised"})),
    );
    let id = &first["proposal_id"];
    let (status, body) = site.send("POST", &format!("/api/v1/proposals/{id}/accept"), None);
    assert_eq!(status, 409, "{body}");
    let fresh = site.ok("POST", &path, None);
    assert_ne!(fresh["proposal_id"], first["proposal_id"], "{fresh}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_contributor_checks_their_own_post_and_no_one_elses() {
    let mut site = Site::start(true).await;
    let admins = site.post();
    site.ok("PUT", "/api/v1/options/facts_sheet", Some(sheet()));
    site.sign_in(Role::Contributor).await;

    let (status, body) = site.send("POST", &format!("/api/v1/posts/{admins}/freshness"), None);
    assert_eq!(status, 403, "{body}");

    let own = site.post();
    let found = site.ok("POST", &format!("/api/v1/posts/{own}/freshness"), None);
    assert!(!found["proposal_id"].is_null(), "{found}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_sheet_is_not_saved_and_a_trashed_post_is_not_checked() {
    let site = Site::start(true).await;
    let mut bad = sheet();
    bad[0]["current"] = json!("<b>2.6</b>");
    let (status, body) = site.send("PUT", "/api/v1/options/facts_sheet", Some(bad));
    assert_eq!(status, 400, "{body}");

    let post = site.post();
    site.ok("DELETE", &format!("/api/v1/posts/{post}"), None);
    let (status, body) = site.send("POST", &format!("/api/v1/posts/{post}/freshness"), None);
    assert_eq!(status, 409, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_route_is_not_there_with_the_flag_off() {
    let site = Site::start(false).await;
    let post = site.post();
    let (status, body) = site.send("POST", &format!("/api/v1/posts/{post}/freshness"), None);
    assert_eq!(status, 404, "{body}");
}
