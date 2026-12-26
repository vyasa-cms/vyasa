//! Helpers shared by the API integration tests. Each test binary compiles
//! this module separately and uses a subset, hence the allow.

#![allow(dead_code, clippy::expect_used, clippy::unwrap_used)]

pub mod stub;

use std::sync::atomic::{AtomicI64, Ordering};

use sqlx::PgPool;
use vyasa_db::models::Role;
use vyasa_db::repo::{NewUser, UsersRepo};

/// The server binary built for these tests.
pub const BIN: &str = env!("CARGO_BIN_EXE_vyasa");

/// Every seeded user gets this password.
pub const PASSWORD: &str = "pw-secret-1";

static NEXT_ID: AtomicI64 = AtomicI64::new(1_000);

/// A user created by [`seed_user`].
pub struct Seeded {
    pub id: i64,
    pub email: String,
    pub password: String,
}

/// Inserts a user with `role` and [`PASSWORD`]. Ids and emails are unique
/// within the process, so one test may seed several users.
pub async fn seed_user(pool: &PgPool, role: Role) -> Seeded {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let email = format!("user{id}@example.com");
    let username = format!("user{id}");
    let hash = vyasa_core::user::password::hash_password(PASSWORD).expect("hash");
    UsersRepo::new(pool.clone())
        .insert(&NewUser {
            id,
            email: &email,
            username: &username,
            display_name: &username,
            password_hash: Some(&hash),
            role,
            bio: "",
        })
        .await
        .expect("seed user");
    Seeded {
        id,
        email,
        password: PASSWORD.to_owned(),
    }
}

/// Signs in and returns the session cookie as `name=value`.
pub fn login_cookie(base: &str, email: &str, password: &str) -> String {
    let resp = ureq::post(&format!("{base}/api/v1/auth/login"))
        .send_json(serde_json::json!({ "email": email, "password": password }))
        .expect("login request");
    assert_eq!(resp.status(), 200, "login {email}");
    resp.all("set-cookie")
        .into_iter()
        .find_map(|c| c.split(';').next().map(str::to_owned))
        .expect("a session cookie")
}

/// Installs and activates a minimal theme (built-in templates, one layout block per template) as the admin signed in
/// with `cookie`; public pages answer `503` until a theme is active.
pub fn install_and_activate_theme(base: &str, cookie: &str) {
    let layout = r#"{
      "index":[{"id":"posts","kind":"latest-posts"}],
      "single":[{"id":"body","kind":"post-content"}],
      "archive":[{"id":"list","kind":"latest-posts"}],
      "page":[{"id":"body","kind":"post-content"}],
      "search":[{"id":"find","kind":"search-box"}],
      "not-found":[{"id":"nf","kind":"content"}]}"#;
    install_and_activate_layout(base, cookie, layout);
}

/// Like [`install_and_activate_theme`], with `layout` as the theme's `layout.json`.
pub fn install_and_activate_layout(base: &str, cookie: &str, layout: &str) {
    use std::io::Write as _;
    let manifest = "name = \"commontest\"\nversion = 1\nauthor = \"t\"\nrequired_api = 1\n";
    let tokens = r##"{"version":1,"colors":{"primary":{"light":"#123456"}}}"##;
    let mut zip = std::io::Cursor::new(Vec::new());
    {
        let mut w = zip::ZipWriter::new(&mut zip);
        for (name, data) in [
            ("manifest.toml", manifest),
            ("tokens.json", tokens),
            ("layout.json", layout),
        ] {
            w.start_file(name, zip::write::SimpleFileOptions::default())
                .expect("zip entry");
            w.write_all(data.as_bytes()).expect("zip write");
        }
        w.finish().expect("zip");
    }
    let boundary = "----vyasacommon";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"t.vytheme\"\r\n\
         Content-Type: application/zip\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(&zip.into_inner());
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let resp = ureq::post(&format!("{base}/api/v1/themes"))
        .set("Cookie", cookie)
        .set(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        )
        .send_bytes(&body)
        .expect("theme install");
    assert_eq!(resp.status(), 201, "theme install");
    let themes: serde_json::Value = ureq::get(&format!("{base}/api/v1/themes"))
        .set("Cookie", cookie)
        .call()
        .expect("themes")
        .into_json()
        .expect("json");
    let id = themes
        .as_array()
        .and_then(|a| a.iter().find(|t| t["name"] == "commontest"))
        .and_then(|t| t["id"].as_i64())
        .expect("installed");
    let resp = ureq::post(&format!("{base}/api/v1/themes/{id}/activate"))
        .set("Cookie", cookie)
        .send_string("")
        .expect("activate");
    assert_eq!(resp.status(), 200, "theme activate");
}
