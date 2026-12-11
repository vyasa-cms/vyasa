//! Cookieless analytics through the running server: an opted-out visitor leaves no row anywhere, a counted one
//! does, and a `/go/` link whose target was typed with characters a `Location` header cannot carry still redirects.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::time::{Duration, Instant};

use serde_json::json;
use vyasa_testkit::{TestDb, TestServer};

const TOKEN: &str = "stp_test_token_for_audience_001";
const BROWSER: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/126 Safari/537.36";

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    }
}

fn cookie_of(r: &ureq::Response, name: &str) -> Option<String> {
    r.all("set-cookie")
        .iter()
        .filter_map(|c| c.split(';').next())
        .find(|kv| kv.starts_with(name))
        .map(std::string::ToString::to_string)
}

/// Rows in the three analytics tables, together.
async fn rows(db: &TestDb) -> i64 {
    sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM page_views) + (SELECT count(*) FROM audience_counts)
                + (SELECT count(*) FROM audience_visitors)",
    )
    .fetch_one(db.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn opted_out_views_leave_no_row_and_go_links_always_redirect() {
    let db = TestDb::new().await;
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_SETUP_TOKEN", TOKEN)
        .start();
    let base = server.base();
    let claimed = http(
        ureq::post(format!("{base}/api/v1/setup/claim").as_str())
            .send_json(json!({"token": TOKEN})),
    );
    let setup_cookie = cookie_of(&claimed, "vy_setup").unwrap();
    let created = http(
        ureq::post(format!("{base}/api/v1/setup/account").as_str())
            .set("cookie", &setup_cookie)
            .send_json(json!({"email": "admin@example.com", "password": "twelve-char-password"})),
    );
    let session = cookie_of(&created, "vy_session").unwrap();
    http(
        ureq::post(format!("{base}/api/v1/setup/content").as_str())
            .set("cookie", &session)
            .send_json(json!({"theme": "blog", "sample_content": true})),
    );
    let home = format!("{base}/");

    // DNT and GPC: the page is served, nothing is written to any of the three tables.
    for (name, value) in [("dnt", "1"), ("sec-gpc", "1")] {
        let r = http(
            ureq::get(&home)
                .set("user-agent", BROWSER)
                .set(name, value)
                .call(),
        );
        assert_eq!(r.status(), 200, "{name}");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rows(&db).await, 0, "an opted-out view must leave no row");

    // The same view without the opt-out is counted (the writes run after the response, so wait for them).
    assert_eq!(
        http(ureq::get(&home).set("user-agent", BROWSER).call()).status(),
        200
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while rows(&db).await == 0 {
        assert!(
            Instant::now() < deadline,
            "a counted view was never written"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // A target typed with a non-ASCII path is stored serialised and redirects.
    let saved = http(
        ureq::put(format!("{base}/api/v1/analytics/links/cafe").as_str())
            .set("cookie", &session)
            .send_json(json!({"url": "https://example.com/café", "conversion": false})),
    );
    assert_eq!(saved.status(), 204);
    let stored: String = sqlx::query_scalar("SELECT url FROM audience_links WHERE name = 'cafe'")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(stored, "https://example.com/caf%C3%A9");
    // A row stored as typed (before this check) is serialised on the way out.
    sqlx::query("INSERT INTO audience_links (name, url, conversion) VALUES ('old', 'https://example.com/ü x', false)")
        .execute(db.pool())
        .await
        .unwrap();
    let no_follow = ureq::builder().redirects(0).build();
    for (name, location) in [
        ("cafe", "https://example.com/caf%C3%A9"),
        ("old", "https://example.com/%C3%BC%20x"),
    ] {
        let r = http(
            no_follow
                .get(format!("{base}/go/{name}").as_str())
                .set("user-agent", BROWSER)
                .call(),
        );
        assert_eq!(r.status(), 307, "{name}");
        assert_eq!(r.header("location"), Some(location), "{name}");
    }
}
