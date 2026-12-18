//! `GET /api/v1/site-audit` over a live server.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

fn send(base: &str, cookie: &str, path: &str, body: Value) -> Value {
    let resp = ureq::post(&format!("{base}{path}"))
        .set("cookie", cookie)
        .send_json(body)
        .unwrap_or_else(|e| panic!("POST {path}: {e}"));
    resp.into_json().unwrap_or(Value::Null)
}

fn entry(base: &str, cookie: &str, kind: &str, title: &str, text: &str) {
    send(
        base,
        cookie,
        "/api/v1/posts",
        json!({"type": kind, "title": title, "status": "published", "content":
            {"schema_version": 1, "blocks": [{"kind": "paragraph", "attrs": {"text": text}}]}}),
    );
}

/// The paths reported under `rule`.
fn of<'a>(report: &'a Value, rule: &str) -> Vec<&'a str> {
    report["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .filter(|f| f["rule"] == rule)
        .map(|f| f["path"].as_str().expect("path"))
        .collect()
}

#[tokio::test]
async fn the_audit_reads_entries_menus_archives_authors_and_redirects() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base();
    let cookie = common::login_cookie(base, &admin.email, &admin.password);

    send(
        base,
        &cookie,
        "/api/v1/terms",
        json!({"taxonomy": "category", "name": "News"}),
    );
    entry(base, &cookie, "page", "Linked", "plain");
    entry(base, &cookie, "page", "Lonely", "plain");
    let links = format!(
        "<a href=\"/linked\">a</a> <a href=\"/category/news\">b</a> \
         <a href=\"/author/user{}\">c</a> <a href=\"/author/nobody\">d</a> \
         <a href=\"/missing\">e</a> <a href=\"/linked.md\">f</a>",
        admin.id
    );
    entry(base, &cookie, "post", "Hub", &links);
    send(
        base,
        &cookie,
        "/api/v1/redirects",
        json!({"from_path": "/old", "to_path": "/also-missing"}),
    );

    let report: Value = ureq::get(&format!("{base}/api/v1/site-audit"))
        .set("cookie", &cookie)
        .call()
        .expect("audit")
        .into_json()
        .expect("json");
    assert_eq!(report["pages"], 3, "{report}");
    assert_eq!(
        of(&report, "broken_link"),
        ["/also-missing", "/author/nobody", "/missing"],
        "{report}"
    );
    assert_eq!(of(&report, "orphan"), ["/lonely"], "{report}");
    assert_eq!(report["errors"], 3, "{report}");

    let author = common::seed_user(db.pool(), Role::Author).await;
    let theirs = common::login_cookie(base, &author.email, &author.password);
    let refused = ureq::get(&format!("{base}/api/v1/site-audit"))
        .set("cookie", &theirs)
        .call();
    assert!(
        matches!(refused, Err(ureq::Error::Status(403, _))),
        "{refused:?}"
    );
}
