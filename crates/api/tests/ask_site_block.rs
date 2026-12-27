//! The `ask-site` block on public pages: only people who may ask see the
//! box, and a page that shows it is never kept for somebody else.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use common::{install_and_activate_layout, login_cookie, seed_user};
use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

/// The style sheet names the classes on every page, so the tests look for
/// the form itself.
const BOX: &str = "<form class=\"vy-ask-form\"";

const LAYOUT: &str = r#"{
  "index":[{"id":"ask","kind":"ask-site"},{"id":"posts","kind":"latest-posts"}],
  "single":[{"id":"body","kind":"post-content"},{"id":"ask","kind":"ask-site"}],
  "archive":[{"id":"list","kind":"latest-posts"}],
  "page":[{"id":"body","kind":"post-content"},{"id":"ask","kind":"ask-site"}],
  "search":[{"id":"find","kind":"search-box"},{"id":"ask","kind":"ask-site"}],
  "not-found":[{"id":"nf","kind":"content"},{"id":"ask","kind":"ask-site"}]}"#;

struct Site {
    db: TestDb,
    server: TestServer,
    admin: String,
}

struct Page {
    status: u16,
    cache_control: String,
    vary: String,
    etag: Option<String>,
    html: String,
}

impl Page {
    fn has_box(&self) -> bool {
        self.html.contains(BOX)
    }

    /// The page shows the box, and nothing on the way may keep it.
    #[track_caller]
    fn assert_box_for_one(&self) {
        assert!(self.has_box(), "no box: {}", self.html);
        assert_eq!(self.cache_control, "private, no-store");
        assert!(self.vary.contains("Cookie"), "vary: {}", self.vary);
        assert_eq!(self.etag, None);
    }
}

impl Site {
    /// A site with the box in its theme, and asking open to editors.
    async fn open() -> Self {
        let db = TestDb::new().await;
        let user = seed_user(db.pool(), Role::Admin).await;
        let server = TestServer::builder(common::BIN, &db).start();
        let admin = login_cookie(server.base(), &user.email, &user.password);
        install_and_activate_layout(server.base(), &admin, LAYOUT);
        let site = Self { db, server, admin };
        site.option("ask_site", &json!("editors"));
        site
    }

    async fn sign_in(&self, role: Role) -> String {
        let user = seed_user(self.db.pool(), role).await;
        login_cookie(self.server.base(), &user.email, &user.password)
    }

    fn send(&self, method: &str, path: &str, body: &Value) -> Value {
        ureq::request(method, &format!("{}{path}", self.server.base()))
            .set("Cookie", &self.admin)
            .send_json(body)
            .unwrap_or_else(|err| panic!("{method} {path}: {err}"))
            .into_json()
            .unwrap_or(Value::Null)
    }

    fn option(&self, key: &str, value: &Value) {
        self.send("PUT", &format!("/api/v1/options/{key}"), value);
    }

    fn entry(&self, slug: &str, more: &Value) {
        let mut entry = json!({
            "type": "page", "title": slug, "slug": slug, "status": "published",
            "content": {"schema_version": 1, "blocks": [
                {"kind": "paragraph", "attrs": {"text": "The bakery opens at seven."}}]},
        });
        let more = more
            .as_object()
            .expect("extra fields are an object")
            .clone();
        entry
            .as_object_mut()
            .expect("an entry is an object")
            .extend(more);
        self.send("POST", "/api/v1/posts", &entry);
    }

    fn get(&self, path: &str, cookie: Option<&str>) -> Page {
        let mut request = ureq::get(&format!("{}{path}", self.server.base()));
        if let Some(cookie) = cookie {
            request = request.set("Cookie", cookie);
        }
        let response = match request.call() {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(err) => panic!("GET {path}: {err}"),
        };
        let header = |name: &str| response.header(name).unwrap_or_default().to_owned();
        Page {
            status: response.status(),
            cache_control: header("Cache-Control"),
            vary: response.all("Vary").join(", "),
            etag: response.header("ETag").map(str::to_owned),
            html: response.into_string().expect("the page is text"),
        }
    }

    fn visit(&self, path: &str) -> Page {
        self.get(path, None)
    }

    fn edit(&self, path: &str) -> Page {
        self.get(path, Some(&self.admin))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_kept_for_visitors_never_holds_the_box() {
    let site = Site::open().await;
    site.entry("hours", &json!({}));
    for path in ["/", "/hours", "/search?s=bakery"] {
        // A visitor first: the page is stored without the box, and an editor
        // still gets the box.
        let first = site.visit(path);
        assert_eq!(first.status, 200, "{path}");
        assert!(!first.has_box(), "{path}");
        site.edit(path).assert_box_for_one();
        // An editor's page was not stored in its place.
        let again = site.visit(path);
        assert!(!again.has_box(), "{path}");
        assert_eq!(again.etag, first.etag, "{path}");
        assert_eq!(again.cache_control, first.cache_control, "{path}");
    }
}

/// Somebody who read the page before they signed in still holds the
/// visitors' page and its tag.
#[tokio::test(flavor = "multi_thread")]
async fn signing_in_brings_the_box_to_a_page_read_before() {
    let site = Site::open().await;
    let etag = site.visit("/").etag.expect("a visitor's page has a tag");
    let ask = |method: &str, cookie: &str| {
        ureq::request(method, &format!("{}/", site.server.base()))
            .set("Cookie", cookie)
            .set("If-None-Match", &etag)
            .call()
            .unwrap()
    };
    assert_eq!(ask("GET", "").status(), 304);
    for method in ["GET", "HEAD"] {
        let page = ask(method, &site.admin);
        assert_eq!(page.status(), 200, "{method}");
        assert_eq!(page.header("Cache-Control"), Some("private, no-store"));
        assert_eq!(page.header("ETag"), None, "{method}");
        assert_eq!(page.into_string().unwrap().contains(BOX), method == "GET");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_editors_page_is_not_kept_when_it_comes_first() {
    let site = Site::open().await;
    site.entry("hours", &json!({}));
    for path in ["/", "/hours", "/search?s=bakery"] {
        site.edit(path).assert_box_for_one();
        let visitor = site.visit(path);
        assert_eq!(visitor.status, 200, "{path}");
        assert!(!visitor.has_box(), "{path}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_page_keeps_the_box_to_editors_too() {
    let site = Site::open().await;
    for _ in 0..2 {
        let editor = site.edit("/no-such-page");
        assert_eq!(editor.status, 404);
        editor.assert_box_for_one();
        let visitor = site.visit("/no-such-page");
        assert_eq!(visitor.status, 404);
        assert!(!visitor.has_box());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_behind_a_password_stays_private() {
    let site = Site::open().await;
    site.entry("members", &json!({"password": "open-sesame"}));
    for _ in 0..2 {
        for page in [site.edit("/members"), site.visit("/members")] {
            assert!(!page.html.contains("opens at seven"), "{}", page.html);
            assert!(!page.cache_control.contains("public"));
        }
        assert!(!site.visit("/members").has_box());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn somebody_who_may_not_ask_gets_no_trace_of_the_block() {
    let site = Site::open().await;
    let reader = site.sign_in(Role::Subscriber).await;
    let author = site.sign_in(Role::Author).await;
    for cookie in [None, Some(reader.as_str()), Some("vy_session=made-up")] {
        let page = site.get("/", cookie);
        assert_eq!(page.status, 200);
        assert!(!page.has_box());
        assert!(!page.html.contains("class=\"vy-ask"), "{}", page.html);
        assert_ne!(page.cache_control, "private, no-store");
    }
    site.get("/", Some(&author)).assert_box_for_one();
}

#[tokio::test(flavor = "multi_thread")]
async fn no_box_while_asking_is_off() {
    let site = Site::open().await;
    site.edit("/").assert_box_for_one();
    site.option("ask_site", &json!("off"));
    assert!(!site.edit("/").has_box());
}

#[tokio::test(flavor = "multi_thread")]
async fn todays_spend_counts_only_questions_of_today() {
    let site = Site::open().await;
    let today = || {
        let usage: Value = serde_json::from_str(&site.edit("/api/v1/ai/usage").html).unwrap();
        usage["ask_site_today_usd"].as_f64()
    };
    assert_eq!(today(), Some(0.0));
    for (id, purpose, cost, before_midnight) in [
        (1_i64, "ask_site", 0.25, false),
        (2, "ask_site", 0.5, true),
        (3, "assist", 0.125, false),
    ] {
        sqlx::query(
            "INSERT INTO ai_logs (id, provider, model, purpose, cost_usd, created_at)
             VALUES ($1, 'anthropic', 'm', $2, $3,
                     CASE WHEN $4 THEN date_trunc('day', now(), 'UTC') - interval '1 second'
                          ELSE now() END)",
        )
        .bind(id)
        .bind(purpose)
        .bind(cost)
        .bind(before_midnight)
        .execute(site.db.pool())
        .await
        .unwrap();
    }
    assert_eq!(today(), Some(0.25));
}
