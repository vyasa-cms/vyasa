//! `POST /api/v1/docs/bundles` on a running server: 404 while docs bundles are off; `publish_docs` decides who may
//! import (an administrator, a key carrying it; not an editor, not a key without it); and the import's own checks
//! (hash form, release prefix) answer 400 before anything is fetched.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vyasa_db::models::Role;
use vyasa_db::repo::ApiKeysRepo;
use vyasa_testkit::{TestDb, TestServer};

const HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
const PREFIX: &str = "https://github.com/example-org/product/releases/download/";

/// How a request is authenticated.
#[derive(Clone, Copy)]
enum As<'a> {
    Cookie(&'a str),
    Key(&'a str),
}

/// Posts `body` to the import route; the status and the error message.
fn import(base: &str, caller: As<'_>, body: &Value) -> (u16, String) {
    let request = ureq::post(&format!("{base}/api/v1/docs/bundles"));
    let request = match caller {
        As::Cookie(cookie) => request.set("cookie", cookie),
        As::Key(raw) => request.set("authorization", &format!("Bearer {raw}")),
    };
    let response = match request.send_json(body.clone()) {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    };
    let status = response.status();
    let message = response
        .into_json::<Value>()
        .ok()
        .and_then(|b| b["message"].as_str().map(str::to_owned))
        .unwrap_or_default();
    (status, message)
}

fn key_hash(raw: &str) -> String {
    hex::encode(Sha256::digest(raw.as_bytes()))
}

#[tokio::test]
async fn the_import_route_is_off_without_docs_bundles() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::builder(common::BIN, &db).start();
    let base = server.base();
    let cookie = common::login_cookie(base, &admin.email, &admin.password);
    let body = json!({"url": format!("{PREFIX}v0.3.0/engine.tar.zst"), "sha256": HASH});
    assert_eq!(import(base, As::Cookie(&cookie), &body).0, 404);
}

#[tokio::test]
async fn publish_docs_decides_who_may_import_and_the_checks_answer_400() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let editor = common::seed_user(db.pool(), Role::Editor).await;
    let keys = ApiKeysRepo::new(db.pool().clone());
    keys.insert(
        98_101,
        admin.id,
        "deploy",
        &key_hash("vy-docs-deploy"),
        &json!(["publish_docs"]),
    )
    .await
    .expect("deploy key");
    keys.insert(
        98_102,
        admin.id,
        "settings",
        &key_hash("vy-settings"),
        &json!(["manage_options", "view_admin"]),
    )
    .await
    .expect("settings key");
    let dir = tempfile::tempdir().expect("tempdir");
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_DOCS_BUNDLES", "true")
        .env("VYASA_DOCS_CACHE_DIR", dir.path().display().to_string())
        .env("VYASA_DOCS_RELEASE_PREFIXES", PREFIX)
        .start();
    let base = server.base();
    let admin_cookie = common::login_cookie(base, &admin.email, &admin.password);
    let editor_cookie = common::login_cookie(base, &editor.email, &editor.password);

    // Off the release prefix: refused before any fetch.
    let off = json!({"url": "https://example.com/engine.tar.zst", "sha256": HASH});
    let (status, message) = import(base, As::Cookie(&editor_cookie), &off);
    assert_eq!(status, 403, "{message}");
    assert!(message.contains("publish_docs"), "{message}");
    let (status, message) = import(base, As::Key("vy-settings"), &off);
    assert_eq!(status, 403, "{message}");
    let (status, message) = import(base, As::Cookie(&admin_cookie), &off);
    assert_eq!(status, 400, "{message}");
    let (status, message) = import(base, As::Key("vy-docs-deploy"), &off);
    assert_eq!(status, 400, "{message}");
    assert!(message.contains("release"), "{message}");

    // A malformed hash.
    let bad_hash = json!({"url": format!("{PREFIX}v0.3.0/engine.tar.zst"), "sha256": "abc"});
    let (status, message) = import(base, As::Key("vy-docs-deploy"), &bad_hash);
    assert_eq!(status, 400, "{message}");
}
