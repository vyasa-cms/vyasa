//! Uploading a file the library already holds returns the library's copy
//! (200) instead of storing it again, also for an SVG, which is stored in
//! its sanitised form rather than as sent.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

mod common;

use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    }
}

/// Uploads `bytes` as `name`; returns the status and the row id.
fn upload(base: &str, cookie: &str, name: &str, mime: &str, bytes: &[u8]) -> (u16, i64) {
    let boundary = "----vyasaduplicate";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let r = http(
        ureq::post(&format!("{base}/api/v1/media"))
            .set("Cookie", cookie)
            .set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&body),
    );
    let status = r.status();
    let v: serde_json::Value = r.into_json().unwrap();
    let id = v["id"]
        .as_i64()
        .or_else(|| v["id"].as_str().and_then(|s| s.parse().ok()))
        .unwrap_or_else(|| panic!("no id in {v}"));
    (status, id)
}

#[tokio::test]
async fn the_same_svg_uploaded_twice_is_one_file() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let dir = std::env::temp_dir().join(format!("vyasa-dup-{}", db.name()));
    std::fs::create_dir_all(dir.join("media")).unwrap();
    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_MEDIA_DIR", dir.join("media").display().to_string())
        .start();
    let base = server.base();
    let cookie = common::login_cookie(base, &admin.email, &admin.password);

    // The sanitiser drops the declaration and the comment, so the stored
    // bytes differ from these.
    let svg = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- drawn in an editor -->\n\
                <svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\">\
                <rect width=\"10\" height=\"10\" class=\"logo\"/></svg>";
    let (first, id) = upload(base, &cookie, "logo.svg", "image/svg+xml", svg);
    assert_eq!(first, 201);
    let (second, again) = upload(base, &cookie, "logo.svg", "image/svg+xml", svg);
    assert_eq!((second, again), (200, id), "the library's copy is returned");

    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 1);
    let _ = std::fs::remove_dir_all(&dir);
}
