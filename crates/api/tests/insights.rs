//! The weekly traffic note, through the server: rules over the site's own view
//! counts, kept as a note an editor reads. A run changes nothing else.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vyasa_db::models::Role;
use vyasa_db::repo::ApiKeysRepo;
use vyasa_testkit::{TestDb, TestServer};

const NOTES: &str = "/api/v1/insights";
const KEY: &str = "vy_insights_key_00000000000001";

struct Site {
    db: TestDb,
    server: TestServer,
    admin: String,
    owner: i64,
}

fn server(db: &TestDb, assistant: bool) -> TestServer {
    TestServer::builder(common::BIN, db)
        .env(
            "VYASA_CMS_ASSISTANT",
            if assistant { "true" } else { "false" },
        )
        .start()
}

impl Site {
    /// A server with the flag as given and the site's switch off.
    async fn start(assistant: bool) -> Self {
        let db = TestDb::new().await;
        // Fixtures and runs count days from the database's today.
        let left: i32 = sqlx::query_scalar(
            "SELECT extract(epoch FROM (CURRENT_DATE + 1)::timestamptz - now())::int",
        )
        .fetch_one(db.pool())
        .await
        .unwrap();
        if left < 120 {
            tokio::time::sleep(Duration::from_secs(u64::try_from(left).unwrap() + 1)).await;
        }
        let user = seed_user(db.pool(), Role::Admin).await;
        let server = server(&db, assistant);
        let admin = login_cookie(server.base(), &user.email, &user.password);
        Self {
            db,
            server,
            admin,
            owner: user.id,
        }
    }

    /// Flag on and the site's switch turned on.
    async fn on() -> Self {
        let site = Self::start(true).await;
        site.switch(true);
        site
    }

    fn switch(&self, on: bool) {
        self.ok("PUT", "/api/v1/options/analytics_insights", Some(json!(on)));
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

    fn send(&self, cookie: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        self.send_as(("Cookie", cookie), method, path, body)
    }

    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.send(&self.admin, method, path, body);
        assert!(status < 300, "{method} {path}: {status} {value}");
        value
    }

    /// An entry in `status`; returns its id and slug.
    async fn post(&self, title: &str, status: &str) -> (i64, String) {
        let post = self.ok(
            "POST",
            "/api/v1/posts",
            Some(json!({"title": title, "content": {"schema_version": 1, "blocks": []}})),
        );
        let id = post["id"].as_i64().unwrap();
        sqlx::query(
            "UPDATE posts SET status = $2,
                    published_at = CASE WHEN $2 = 'published' THEN now() END
             WHERE id = $1",
        )
        .bind(id)
        .bind(status)
        .execute(self.db.pool())
        .await
        .unwrap();
        (id, post["slug"].as_str().unwrap().to_owned())
    }

    /// `views` on each day from `newest` to `oldest` days ago; 0 is today.
    async fn views(&self, path: &str, referrer: &str, newest: i32, oldest: i32, views: i64) {
        sqlx::query(
            "INSERT INTO page_views (day, path, referrer, views)
             SELECT CURRENT_DATE - d, $1, $2, $3 FROM generate_series($4::int, $5::int) AS d",
        )
        .bind(path)
        .bind(referrer)
        .bind(views)
        .bind(newest)
        .bind(oldest)
        .execute(self.db.pool())
        .await
        .unwrap();
    }

    /// Eight weeks at 2 a day and then a week at 20.
    async fn rising(&self, path: &str) {
        self.views(path, "", 1, 7, 20).await;
        self.views(path, "", 8, 56, 2).await;
    }

    fn notes(&self) -> Vec<Value> {
        self.ok("GET", NOTES, None).as_array().unwrap().clone()
    }

    /// The note whose `key` is `is`, once it is no longer running.
    fn finished(&self, key: &str, is: &str) -> Value {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(note) = self.notes().into_iter().find(|note| note[key] == is) {
                if note["status"] != "running" {
                    return note;
                }
            }
            assert!(Instant::now() < until, "no note finished");
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// Asks for a note and waits for it.
    fn run(&self) -> Value {
        let started = self.ok("POST", NOTES, None);
        self.finished("id", started["id"].as_str().unwrap())
    }

    async fn day(&self, ago: i32) -> String {
        sqlx::query_scalar("SELECT (CURRENT_DATE - $1::int)::text")
            .bind(ago)
            .fetch_one(self.db.pool())
            .await
            .unwrap()
    }

    /// Everything a run must leave as it was.
    async fn content(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        for table in [
            "posts",
            "post_revisions",
            "content_proposals",
            "menus",
            "menu_items",
            "terms",
            "term_relationships",
            "options",
            "redirects",
            "page_views",
        ] {
            let rows: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT coalesce(string_agg(t::text, E'\\n' ORDER BY t::text), '') FROM {table} t"
            )))
            .fetch_one(self.db.pool())
            .await
            .unwrap();
            out.push((table, rows));
        }
        out
    }
}

/// The subjects of a note's findings of one kind.
fn subjects<'a>(note: &'a Value, kind: &str) -> Vec<&'a str> {
    note["report"]["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("no findings in {note}"))
        .iter()
        .filter(|f| f["kind"] == kind)
        .map(|f| f["subject"].as_str().unwrap())
        .collect()
}

#[tokio::test]
async fn an_insight_run_changes_nothing() {
    let site = Site::on().await;
    let (_, slug) = site.post("Harbour walk", "published").await;
    let path = format!("/post/{slug}");
    site.rising(&path).await;

    let before = site.content().await;
    let note = site.run();

    assert_eq!(note["status"], "done", "{note}");
    assert_eq!(subjects(&note, "rising"), [path.as_str()], "{note}");
    // With no model set up the note says that it has no text.
    assert_eq!(note["text"], Value::Null, "{note}");
    assert!(
        note["not_done"].as_str().unwrap().contains("not available"),
        "{note}"
    );
    assert_eq!(note["week_end"], site.day(1).await);
    assert_eq!(site.content().await, before);
    let one = site.ok(
        "GET",
        &format!("{NOTES}/{}", note["id"].as_str().unwrap()),
        None,
    );
    assert_eq!(one, note);
}

#[tokio::test]
async fn only_what_a_signed_out_reader_can_open_is_a_subject() {
    let site = Site::on().await;
    let (_, open) = site.post("Open entry", "published").await;
    let mut hidden = vec!["/search".to_owned(), "/docs/start".to_owned()];
    for (title, status) in [
        ("Later", "scheduled"),
        ("Ours", "private"),
        ("Notes", "draft"),
    ] {
        let (_, slug) = site.post(title, status).await;
        hidden.push(format!("/post/{slug}"));
    }
    let (locked, slug) = site.post("Locked", "published").await;
    sqlx::query("UPDATE posts SET password_hash = 'x' WHERE id = $1")
        .bind(locked)
        .execute(site.db.pool())
        .await
        .unwrap();
    hidden.push(format!("/post/{slug}"));
    for path in &hidden {
        site.rising(path).await;
    }
    site.rising(&format!("/post/{open}")).await;

    let note = site.run();

    assert_eq!(
        subjects(&note, "rising"),
        [format!("/post/{open}").as_str()],
        "{note}"
    );
}

#[tokio::test]
async fn today_is_not_counted() {
    let site = Site::on().await;
    let (_, slug) = site.post("Quiet", "published").await;
    let path = format!("/post/{slug}");
    // Three busy days and today's fourth would double the week's median day.
    site.views(&path, "", 0, 3, 20).await;
    site.views(&path, "", 4, 56, 2).await;
    // A host seen on two complete days and today is not yet new.
    site.views(&path, "example.net", 0, 2, 30).await;

    let note = site.run();

    assert_eq!(note["status"], "done", "{note}");
    assert_eq!(note["report"]["findings"], json!([]), "{note}");
}

#[tokio::test]
async fn a_short_history_gets_no_note() {
    let site = Site::on().await;
    let (_, slug) = site.post("Young", "published").await;
    let path = format!("/post/{slug}");
    site.views(&path, "", 1, 34, 20).await;

    let (status, refused) = site.send(&site.admin, "POST", NOTES, None);
    assert_eq!(status, 400, "{refused}");
    assert_eq!(site.notes(), Vec::<Value>::new());

    // A day older there is a note, which says it cannot yet call a host new.
    site.views(&path, "", 35, 35, 20).await;
    let note = site.run();
    assert_eq!(note["report"]["new_referrers_judged"], false, "{note}");
}

#[tokio::test]
async fn a_moved_entry_is_no_trend() {
    let site = Site::on().await;
    let (_, slug) = site.post("New home", "published").await;
    let path = format!("/post/{slug}");
    sqlx::query("INSERT INTO redirects (from_path, to_path) VALUES ('/post/old-home', $1)")
        .bind(&path)
        .execute(site.db.pool())
        .await
        .unwrap();
    // Without the old address the new one would have gone from 1 to 20 a day.
    site.views("/post/old-home", "", 8, 56, 20).await;
    site.views(&path, "", 8, 56, 1).await;
    site.views(&path, "", 1, 7, 20).await;

    let note = site.run();

    assert_eq!(note["status"], "done", "{note}");
    assert_eq!(note["report"]["findings"], json!([]), "{note}");
}

#[tokio::test]
async fn two_runs_make_one_note() {
    let site = Site::on().await;
    let (_, slug) = site.post("Twice", "published").await;
    site.rising(&format!("/post/{slug}")).await;

    let first = site.run();
    let second = site.run();

    // The week keeps one note; the new run does not answer to the old id.
    assert_ne!(second["id"], first["id"]);
    assert_eq!(site.notes(), [second]);

    // While one runs no other starts.
    sqlx::query("UPDATE insight_notes SET status = 'running'")
        .execute(site.db.pool())
        .await
        .unwrap();
    let (status, refused) = site.send(&site.admin, "POST", NOTES, None);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(site.notes().len(), 1);
}

#[tokio::test]
async fn the_weekly_look_makes_a_note_and_ends_one_cut_off() {
    let mut site = Site::on().await;
    let (_, slug) = site.post("Weekly", "published").await;
    site.rising(&format!("/post/{slug}")).await;
    // A note of nine days ago that a stopped server left running.
    sqlx::query(
        "INSERT INTO insight_notes (id, week_end, created_at)
         VALUES (1, CURRENT_DATE - 9, now() - interval '9 days')",
    )
    .execute(site.db.pool())
    .await
    .unwrap();

    // The look runs as the server starts.
    site.server = server(&site.db, true);
    let week_end = site.day(1).await;
    let note = site.finished("week_end", &week_end);

    assert_eq!(note["status"], "done", "{note}");
    let old = site.ok("GET", &format!("{NOTES}/1"), None);
    assert_eq!(old["status"], "failed", "{old}");
}

#[tokio::test]
async fn nothing_runs_until_the_site_turns_it_on() {
    let mut site = Site::start(true).await;
    let (_, slug) = site.post("Off", "published").await;
    site.rising(&format!("/post/{slug}")).await;

    let (status, refused) = site.send(&site.admin, "POST", NOTES, None);
    assert_eq!(status, 400, "{refused}");
    site.server = server(&site.db, true);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(site.notes(), Vec::<Value>::new());
}

#[tokio::test]
async fn every_route_is_404_with_the_flag_off() {
    let site = Site::start(false).await;
    for (method, path) in [
        ("GET", NOTES.to_owned()),
        ("GET", format!("{NOTES}/1")),
        ("POST", NOTES.to_owned()),
    ] {
        let (status, body) = site.send(&site.admin, method, &path, None);
        assert_eq!(status, 404, "{method} {path}: {body}");
        assert_eq!(body["code"], "route_not_found", "{method} {path}: {body}");
    }
}

#[tokio::test]
async fn an_author_cannot_read_a_note() {
    let site = Site::on().await;
    let author = seed_user(site.db.pool(), Role::Author).await;
    let author = login_cookie(site.server.base(), &author.email, &author.password);
    let hash = hex::encode(Sha256::digest(KEY.as_bytes()));
    ApiKeysRepo::new(site.db.pool().clone())
        .insert(
            97_601,
            site.owner,
            "insights",
            &hash,
            &json!(["edit_posts", "edit_others"]),
        )
        .await
        .expect("key");
    let bearer = format!("Bearer {KEY}");

    for (method, path) in [
        ("GET", NOTES.to_owned()),
        ("GET", format!("{NOTES}/1")),
        ("POST", NOTES.to_owned()),
    ] {
        let (status, body) = site.send(&author, method, &path, None);
        assert_eq!(status, 403, "{method} {path}: {body}");
        // A signed-in person only: a key of the owner is no one.
        let (status, body) = site.send_as(("Authorization", &bearer), method, &path, None);
        assert_eq!(status, 401, "{method} {path}: {body}");
    }
}
