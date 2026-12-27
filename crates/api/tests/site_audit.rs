//! Site audits through the server: what is read, what is reported, who may
//! ask, and that nothing on the site changes.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vyasa_db::models::Role;
use vyasa_db::repo::{ApiKeysRepo, SiteAuditsRepo};
use vyasa_testkit::{TestDb, TestServer};

const AUDITS: &str = "/api/v1/audits";
const KEY: &str = "vy_site_audit_key_000000000001";

struct Site {
    db: TestDb,
    server: TestServer,
    admin: String,
    admin_id: i64,
}

/// A page made for a test.
struct Made {
    id: i64,
    slug: String,
}

impl Site {
    async fn start(assistant: bool) -> Self {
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
        let admin_id = sqlx::query_scalar("SELECT id FROM users WHERE email = $1")
            .bind(&user.email)
            .fetch_one(db.pool())
            .await
            .unwrap();
        Self {
            db,
            server,
            admin,
            admin_id,
        }
    }

    fn send_as(
        &self,
        header: (&str, &str),
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let request =
            ureq::request(method, &format!("{}{path}", self.server.base())).set(header.0, header.1);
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

    fn send(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.send_as(("Cookie", &self.admin), method, path, body)
    }

    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.send(method, path, body);
        assert!(status < 300, "{method} {path}: {status} {value}");
        value
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement)
            .execute(self.db.pool())
            .await
            .unwrap();
    }

    /// A post with one paragraph per text, left in `status`.
    async fn page(&self, title: &str, texts: &[String], status: &str) -> Made {
        let blocks: Vec<Value> = texts
            .iter()
            .map(|text| json!({"kind": "paragraph", "attrs": {"text": text}}))
            .collect();
        let made = self.ok(
            "POST",
            "/api/v1/posts",
            Some(json!({
                "title": title,
                "content": {"schema_version": 1, "blocks": blocks},
            })),
        );
        let id = made["id"]
            .as_i64()
            .or_else(|| made["id"].as_str()?.parse().ok())
            .unwrap();
        sqlx::query(
            "UPDATE posts SET status = $2,
                 published_at = CASE WHEN $2 = 'published' THEN now()
                                     WHEN $2 = 'scheduled' THEN now() + interval '1 day' END
             WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .execute(self.db.pool())
        .await
        .unwrap();
        let slug = made["slug"].as_str().unwrap().to_owned();
        Made { id, slug }
    }

    /// Starts an audit and waits for its report.
    async fn audit(&self) -> Value {
        let started = self.ok("POST", AUDITS, None);
        let path = format!("{AUDITS}/{}", started["id"].as_str().unwrap());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let report = self.ok("GET", &path, None);
            if report["status"] != "running" {
                assert_eq!(report["status"], "done", "{report}");
                return report;
            }
            assert!(Instant::now() < deadline, "the audit never ended: {report}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    fn findings(&self, report: &Value, query: &str) -> Vec<Value> {
        let id = report["id"].as_str().unwrap();
        let page = self.ok("GET", &format!("{AUDITS}/{id}/findings{query}"), None);
        page["findings"].as_array().unwrap().clone()
    }

    /// Every row of the tables an audit must leave alone.
    async fn content(&self) -> Vec<Value> {
        let mut all = Vec::new();
        for table in [
            "posts",
            "post_revisions",
            "menus",
            "menu_items",
            "options",
            "redirects",
            "content_proposals",
        ] {
            let rows: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text), '[]')
                 FROM {table} t"
            )))
            .fetch_one(self.db.pool())
            .await
            .unwrap();
            all.push(rows);
        }
        all
    }
}

fn link(slug: &str) -> String {
    format!("<a href=\"/post/{slug}\">the other story</a>")
}

fn of_kind<'a>(findings: &'a [Value], kind: &str) -> Vec<&'a Value> {
    findings.iter().filter(|f| f["kind"] == kind).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_audit_changes_nothing() {
    let site = Site::start(true).await;
    let target = site.page("Target", &[], "published").await;
    site.page(
        "Source",
        &[link(&target.slug), link("nowhere-at-all")],
        "published",
    )
    .await;
    site.sql("INSERT INTO menus (id, name, slug) VALUES (40, 'Audited', 'audited-40')")
        .await;
    site.sql("INSERT INTO menu_items (id, menu_id, label, url) VALUES (41, 40, 'Gone', '/gone')")
        .await;
    site.sql("INSERT INTO redirects (from_path, to_path) VALUES ('/old', '/older')")
        .await;

    let before = site.content().await;
    let report = site.audit().await;
    assert_eq!(report["pages"], 2, "{report}");
    assert!(!site.findings(&report, "").is_empty(), "{report}");
    assert_eq!(site.content().await, before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_to_a_draft_is_broken() {
    let site = Site::start(true).await;
    let draft = site.page("Unfinished", &[], "draft").await;
    let source = site.page("Source", &[link(&draft.slug)], "published").await;

    let report = site.audit().await;
    let findings = site.findings(&report, "?kind=broken_link");
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0]["post_id"], source.id.to_string());
    assert_eq!(findings[0]["stale"], false);
    let id = report["id"].as_str().unwrap();
    let unknown = format!("{AUDITS}/{id}/findings?kind=broken_links");
    let (status, value) = site.send("GET", &unknown, None);
    assert_eq!(status, 400, "{value}");
    assert_eq!(report["counts"]["broken_link"], 1, "{report}");

    // The page changed since it was read.
    sqlx::query("UPDATE posts SET title = 'Source, rewritten' WHERE id = $1")
        .bind(source.id)
        .execute(site.db.pool())
        .await
        .unwrap();
    let findings = site.findings(&report, "?kind=broken_link");
    assert_eq!(findings[0]["stale"], true, "{findings:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_only_a_draft_links_to_is_one() {
    let site = Site::start(true).await;
    let target = site.page("Target", &[], "published").await;
    site.page("Unfinished", &[link(&target.slug)], "draft")
        .await;

    let report = site.audit().await;
    let findings = site.findings(&report, "");
    let orphans = of_kind(&findings, "orphan");
    let id = target.id.to_string();
    assert!(orphans.iter().any(|f| f["post_id"] == id), "{findings:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_menu_no_layout_renders_links_to_nothing() {
    let site = Site::start(true).await;
    let shown = site.page("Shown", &[], "published").await;
    let hidden = site.page("Hidden", &[], "published").await;
    site.sql("UPDATE themes SET is_active = false").await;
    site.sql(
        "INSERT INTO themes (id, name, version, is_active, tokens, layout)
         VALUES (90, 'audited', 1, true, '{}',
                 '{\"page\": [{\"kind\": \"menu\", \"settings\": {\"slug\": \"used\"}}]}')",
    )
    .await;
    site.sql(
        "INSERT INTO menus (id, name, slug) VALUES (40, 'Used', 'used'), (41, 'Unused', 'unused')",
    )
    .await;
    site.sql(
        "INSERT INTO menu_items (id, menu_id, label, url)
         VALUES (40, 40, 'Page', '/post/shown'), (41, 41, 'Page', '/post/hidden')",
    )
    .await;
    assert_eq!(
        (shown.slug.as_str(), hidden.slug.as_str()),
        ("shown", "hidden")
    );

    let report = site.audit().await;
    let findings = site.findings(&report, "?kind=orphan");
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0]["post_id"], hidden.id.to_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn drafts_private_scheduled_and_password_entries_are_not_audited() {
    let site = Site::start(true).await;
    let broken = [link("nowhere-at-all")];
    for status in ["draft", "private", "scheduled"] {
        site.page(&format!("A {status} one"), &broken, status).await;
    }
    let locked = site.page("Locked", &broken, "published").await;
    sqlx::query("UPDATE posts SET password_hash = 'x' WHERE id = $1")
        .bind(locked.id)
        .execute(site.db.pool())
        .await
        .unwrap();
    // A link to a password page opens its password form, so it is not broken.
    site.page("Open", &[link(&locked.slug)], "published").await;

    let report = site.audit().await;
    assert_eq!(report["pages"], 1, "{report}");
    assert_eq!(report["skipped"], 1, "{report}");
    let findings = site.findings(&report, "?kind=broken_link");
    assert!(findings.is_empty(), "{findings:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_audits_do_not_run_at_once() {
    let site = Site::start(true).await;
    let repo = SiteAuditsRepo::new(site.db.pool().clone());
    let (first, second) = tokio::join!(repo.start(None), repo.start(None));
    let started = [first.unwrap(), second.unwrap()];
    assert_eq!(started.iter().flatten().count(), 1, "{started:?}");

    let (status, value) = site.send("POST", AUDITS, None);
    assert_eq!(status, 409, "{value}");
    let id = started.iter().flatten().next().unwrap().id;
    site.ok("POST", &format!("{AUDITS}/{id}/cancel"), None);
    let (status, value) = site.send("POST", &format!("{AUDITS}/{id}/cancel"), None);
    assert_eq!(status, 409, "{value}");
    site.audit().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_off_audit_is_failed_at_the_next_start() {
    let site = Site::start(true).await;
    site.sql(
        "INSERT INTO site_audits (id, created_at, started_at)
         VALUES (50, now() - interval '1 hour', now() - interval '1 hour')",
    )
    .await;

    site.audit().await;
    let old = site.ok("GET", &format!("{AUDITS}/50"), None);
    assert_eq!(old["status"], "failed", "{old}");
    assert_eq!(old["note"], "the run was cut off", "{old}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_audit_is_taken_up_once() {
    let site = Site::start(true).await;
    let repo = SiteAuditsRepo::new(site.db.pool().clone());
    let id = repo.start(None).await.unwrap().unwrap().id;

    assert!(repo.is_waiting(id).await.unwrap());
    assert!(repo.take_up(id).await.unwrap());
    assert!(!repo.take_up(id).await.unwrap());
    assert!(!repo.is_waiting(id).await.unwrap());
    assert_eq!(repo.get(id).await.unwrap().status, "running");
}

#[tokio::test(flavor = "multi_thread")]
async fn every_batch_is_read_and_an_unreadable_document_is_skipped() {
    let site = Site::start(true).await;
    site.page("Seed", &["words".to_owned()], "published").await;
    site.sql(
        "INSERT INTO posts (id, type, status, slug, title, content, author_id, published_at)
         SELECT 1000 + n, type, status, 'bulk-' || n, title, content, author_id, published_at
         FROM posts, generate_series(1, 101) AS n WHERE slug = 'seed'",
    )
    .await;
    site.sql("UPDATE posts SET content = '\"broken\"'::jsonb WHERE id = 1001")
        .await;

    let report = site.audit().await;
    assert_eq!(report["status"], "done", "{report}");
    assert_eq!(report["pages"], 101, "{report}");
    assert_eq!(report["skipped"], 1, "{report}");
}

/// Every audit route, against the audit with id 60.
fn routes() -> [(&'static str, String); 5] {
    [
        ("POST", AUDITS.to_owned()),
        ("GET", AUDITS.to_owned()),
        ("GET", format!("{AUDITS}/60")),
        ("GET", format!("{AUDITS}/60/findings")),
        ("POST", format!("{AUDITS}/60/cancel")),
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn an_author_cannot_read_an_audit() {
    let site = Site::start(true).await;
    site.sql("INSERT INTO site_audits (id, status) VALUES (60, 'done')")
        .await;
    let user = seed_user(site.db.pool(), Role::Author).await;
    let author = login_cookie(site.server.base(), &user.email, &user.password);
    for (method, path) in routes() {
        let (status, value) = site.send_as(("Cookie", &author), method, &path, None);
        assert_eq!(status, 403, "{method} {path}: {value}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_api_key_cannot_start_one() {
    let site = Site::start(true).await;
    let hash = hex::encode(Sha256::digest(KEY.as_bytes()));
    ApiKeysRepo::new(site.db.pool().clone())
        .insert(
            70,
            site.admin_id,
            "audits",
            &hash,
            &json!(["edit_posts", "edit_others"]),
        )
        .await
        .unwrap();
    let bearer = format!("Bearer {KEY}");
    let (status, value) = site.send_as(("Authorization", &bearer), "POST", AUDITS, None);
    assert_eq!(status, 401, "{value}");
    let made: i64 = sqlx::query_scalar("SELECT count(*) FROM site_audits")
        .fetch_one(site.db.pool())
        .await
        .unwrap();
    assert_eq!(made, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn every_route_is_404_with_the_flag_off() {
    let site = Site::start(false).await;
    site.sql("INSERT INTO site_audits (id, status) VALUES (60, 'done')")
        .await;
    for (method, path) in routes() {
        let (status, value) = site.send(method, &path, None);
        assert_eq!(status, 404, "{method} {path}: {value}");
    }
}
