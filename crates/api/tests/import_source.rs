//! The kept source of an imported entry: who may read and remove it.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use serde_json::{json, Value};
use sqlx::PgPool;
use vyasa_db::models::Role;
use vyasa_db::repo::{ImportedSourcesRepo, NewUser, UsersRepo};
use vyasa_testkit::{TestDb, TestServer};

async fn seed(pool: &PgPool) {
    let hash = vyasa_core::user::password::hash_password("pw-secret-1").unwrap();
    for (id, name, role) in [
        (82_101, "isadmin", Role::Admin),
        (82_102, "isauthor", Role::Author),
        (82_103, "iseditor", Role::Editor),
    ] {
        UsersRepo::new(pool.clone())
            .insert(&NewUser {
                id,
                email: &format!("{name}@example.com"),
                username: name,
                display_name: name,
                password_hash: Some(&hash),
                role,
                bio: "",
            })
            .await
            .expect("user");
    }
}

fn login(base: &str, name: &str) -> String {
    let resp = ureq::post(&format!("{base}/api/v1/auth/login"))
        .send_json(json!({"email": format!("{name}@example.com"), "password": "pw-secret-1"}))
        .expect("login");
    let cookie = resp.header("set-cookie").expect("cookie");
    cookie.split(';').next().expect("pair").to_owned()
}

fn status(result: Result<ureq::Response, ureq::Error>) -> u16 {
    match result {
        Ok(r) => r.status(),
        Err(ureq::Error::Status(code, _)) => code,
        Err(e) => panic!("transport: {e}"),
    }
}

#[tokio::test]
async fn the_kept_source_is_read_and_removed_by_whoever_may_edit_the_entry() {
    let db = TestDb::new().await;
    seed(db.pool()).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base();
    let admin = login(base, "isadmin");
    let author = login(base, "isauthor");
    let editor = login(base, "iseditor");

    let created: Value = ureq::post(&format!("{base}/api/v1/posts"))
        .set("cookie", &admin)
        .send_json(json!({"title": "Old", "content": {"schema_version": 1, "blocks": []}}))
        .expect("create")
        .into_json()
        .expect("json");
    let id = created["id"].as_i64().expect("id");
    let url = format!("{base}/api/v1/posts/{id}/import-source");
    let get = |who: &str| ureq::get(&url).set("cookie", who).call();
    let delete = |who: &str| ureq::delete(&url).set("cookie", who).call();

    assert_eq!(status(get(&admin)), 404, "nothing kept yet");
    ImportedSourcesRepo::new(db.pool().clone())
        .insert(id, "<p>old</p>", &["one warning".to_owned()])
        .await
        .expect("keep");

    let kept: Value = get(&admin).expect("get").into_json().expect("json");
    assert_eq!(kept["html"], "<p>old</p>");
    assert_eq!(kept["warnings"], json!(["one warning"]));

    assert_eq!(status(get(&author)), 403, "someone else's entry");
    assert_eq!(status(delete(&author)), 403);
    assert_eq!(status(get(&editor)), 200, "an editor edits anyone's entry");
    assert_eq!(status(delete(&editor)), 204);
    assert_eq!(status(delete(&admin)), 404);
    assert_eq!(status(get(&admin)), 404);

    // Deleting the entry for good takes its source with it.
    let sources = ImportedSourcesRepo::new(db.pool().clone());
    sources.insert(id, "<p>old</p>", &[]).await.expect("keep");
    let entry = format!("{base}/api/v1/posts/{id}?force=true");
    let deleted = ureq::delete(&entry).set("cookie", &admin).call();
    assert!(status(deleted) < 300);
    assert!(sources.get(id).await.expect("get").is_none());
}
