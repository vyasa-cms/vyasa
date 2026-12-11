//! What a page loads from this origin is linked so a browser (and a CDN)
//! can keep it: a theme's bundled files and the components script by a
//! content hash, served `immutable` for that hash and with the old short
//! policy otherwise; the custom stylesheet linked by its hash, and not at
//! all while the site has none.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use serde_json::json;
use sha2::{Digest, Sha256};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

const IMMUTABLE: &str = "public, max-age=31536000, immutable";

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => resp,
        Err(e) => panic!("transport: {e}"),
    }
}

fn get(base: &str, path: &str) -> ureq::Response {
    http(ureq::get(format!("{base}{path}").as_str()).call())
}

fn cache_of(base: &str, path: &str) -> String {
    let resp = get(base, path);
    assert_eq!(resp.status(), 200, "{path}");
    resp.header("cache-control").unwrap_or_default().to_owned()
}

/// The value of the first `attr="…"` whose value starts with `prefix`.
fn link<'a>(html: &'a str, attr: &str, prefix: &str) -> Option<&'a str> {
    html.split(&format!("{attr}=\""))
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .find(|v| v.starts_with(prefix))
}

/// The theme stylesheet a page links: `/theme-assets/<hash>.css`.
fn theme_css_href(html: &str) -> String {
    html.split("href=\"")
        .skip(1)
        .filter_map(|r| r.split('"').next())
        .find(|h| {
            h.starts_with("/theme-assets/")
                && std::path::Path::new(h)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("css"))
        })
        .expect("the theme stylesheet")
        .to_owned()
}

#[tokio::test]
async fn pages_link_what_they_load_by_hash() {
    let db = TestDb::new().await;
    // A picture the active theme bundles, named by its stylesheet.
    let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
    let sha = hex::encode(Sha256::digest(&svg));
    let v = &sha[..16];
    // The first start seeds and activates the starter theme; the server
    // under test starts after the edits, so no cache holds the old theme.
    drop(TestServer::builder(common::BIN, &db).start());
    let theme_id: i64 = sqlx::query_scalar("SELECT id FROM themes WHERE is_active = true")
        .fetch_one(db.pool())
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO theme_files (theme_id, path, content_type, sha256, bytes)
         VALUES ($1, 'images/dot.svg', 'image/svg+xml', $2, $3)",
    )
    .bind(theme_id)
    .bind(&sha)
    .bind(&svg)
    .execute(db.pool())
    .await
    .unwrap();
    sqlx::query("UPDATE themes SET assets = COALESCE(assets, '{}'::jsonb) || $2 WHERE id = $1")
        .bind(theme_id)
        .bind(json!({"css": ".x{background:url(images/dot.svg)}"}))
        .execute(db.pool())
        .await
        .unwrap();
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::builder(common::BIN, &db).start();
    let base = server.base();

    let home = get(base, "/");
    assert_eq!(home.status(), 200);
    let html = home.into_string().unwrap();

    // The theme stylesheet names the picture by its hash; the picture is
    // immutable for that hash only.
    let css_href = theme_css_href(&html);
    let css = get(base, &css_href).into_string().unwrap();
    assert!(css.contains(&format!("url(images/dot.svg?v={v})")), "{css}");
    assert_eq!(cache_of(base, &css_href), IMMUTABLE);
    assert_eq!(
        cache_of(base, &format!("/theme-assets/images/dot.svg?v={v}")),
        IMMUTABLE
    );
    let short = "public, max-age=60, must-revalidate";
    assert_eq!(cache_of(base, "/theme-assets/images/dot.svg"), short);
    assert_eq!(
        cache_of(base, "/theme-assets/images/dot.svg?v=0000000000000000"),
        short
    );

    // The components script: linked by its hash, immutable for it.
    let script = link(&html, "src", "/theme-assets/components.js")
        .expect("the components script")
        .to_owned();
    assert!(
        script.starts_with("/theme-assets/components.js?v="),
        "{script}"
    );
    assert_eq!(cache_of(base, &script), IMMUTABLE);
    assert_eq!(
        cache_of(base, "/theme-assets/components.js"),
        "public, max-age=0, must-revalidate"
    );

    // No custom CSS: no link, so no render-blocking request for nothing.
    assert!(!html.contains("/custom.css"), "{html}");

    // With some: linked by its hash, which the route caches for good.
    let cookie = common::login_cookie(base, &admin.email, &admin.password);
    let saved = http(
        ureq::put(format!("{base}/api/v1/options/custom_css").as_str())
            .set("cookie", &cookie)
            .send_json(json!("body { color: teal; }")),
    );
    assert!(saved.status() < 300, "{}", saved.status());
    let html = get(base, "/").into_string().unwrap();
    let custom = link(&html, "href", "/custom.css")
        .expect("the custom stylesheet")
        .to_owned();
    assert!(custom.starts_with("/custom.css?v="), "{custom}");
    assert_eq!(cache_of(base, &custom), IMMUTABLE);
    assert_eq!(cache_of(base, "/custom.css"), "public, max-age=60");
    assert_eq!(cache_of(base, "/custom.css?v=stale"), "public, max-age=60");

    a_theme_file_change_keeps_every_link_styled(base, &cookie, theme_id, &css_href);
}

/// A file the stylesheet names changes in the active theme, without a new
/// theme version.
fn a_theme_file_change_keeps_every_link_styled(
    base: &str,
    cookie: &str,
    theme_id: i64,
    css_href: &str,
) {
    // The next page links a stylesheet that exists and names the new
    // picture, so the site never goes unstyled.
    let svg2 = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"2\"/>".to_vec();
    let v2 = hex::encode(Sha256::digest(&svg2))[..16].to_owned();
    let put = http(
        ureq::put(format!("{base}/api/v1/themes/{theme_id}/files/images/dot.svg").as_str())
            .set("cookie", cookie)
            .send_bytes(&svg2),
    );
    assert_eq!(put.status(), 200);
    let html = get(base, "/").into_string().unwrap();
    let new_href = theme_css_href(&html);
    assert_ne!(new_href, css_href, "the stylesheet URL follows the file");
    let resp = get(base, &new_href);
    assert_eq!(resp.status(), 200, "{new_href}");
    let css = resp.into_string().unwrap();
    assert!(
        css.contains(&format!("url(images/dot.svg?v={v2})")),
        "{css}"
    );
    assert_eq!(cache_of(base, &new_href), IMMUTABLE);
    // A page rendered before the change (in flight during the purge, or an
    // edge copy) still links the old hash: it gets today's stylesheet under
    // the short policy, not a 404.
    let old = get(base, css_href);
    assert_eq!(old.status(), 200, "{css_href}");
    assert!(
        old.into_string()
            .unwrap()
            .contains(&format!("url(images/dot.svg?v={v2})")),
        "the old URL serves the current body"
    );
    assert_eq!(cache_of(base, css_href), "public, max-age=60");
    // A theme with no script still answers 404 for a script hash.
    assert_eq!(get(base, "/theme-assets/0000000000000000.js").status(), 404);
}

#[tokio::test]
async fn a_missing_rendition_is_not_cached_for_good() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::builder(common::BIN, &db).start();
    let base = server.base();
    let cookie = common::login_cookie(base, &admin.email, &admin.password);
    // An SVG gets no renditions: `?variant=` serves the original.
    let boundary = "----vyasacache";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"dot.svg\"\r\nContent-Type: image/svg+xml\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"4\" height=\"4\"/>");
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let up = http(
        ureq::post(&format!("{base}/api/v1/media"))
            .set("cookie", &cookie)
            .set(
                "content-type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&body),
    );
    assert_eq!(up.status(), 201);
    let v: serde_json::Value = up.into_json().unwrap();
    let id = v["id"]
        .as_i64()
        .or_else(|| v["id"].as_str().and_then(|s| s.parse().ok()))
        .expect("id");

    assert_eq!(
        cache_of(base, &format!("/api/v1/media/{id}/raw")),
        IMMUTABLE
    );
    // The original under a rendition's URL: kept a few minutes, not a
    // year, so the rendition replaces it once it exists.
    assert_eq!(
        cache_of(base, &format!("/api/v1/media/{id}/raw?variant=large")),
        "public, max-age=300"
    );
}
