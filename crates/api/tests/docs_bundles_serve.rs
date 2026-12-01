//! Docs bundles on a running server (`VYASA_DOCS_BUNDLES`): a bundled page in the theme's docs layout, with the
//! sidebar marked, the switcher and older-version banner built from the channels, a canonical to the latest version's
//! page, and a strong ETag answered with `304`; the version search (`_search`) and `GET /api/v1/docs/status`.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use std::path::Path;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vyasa_core::docs_bundles::manifest::bundle_id_of;
use vyasa_core::docs_bundles::{activate_unpacked, ActivateRequest, Cache};
use vyasa_db::models::Role;
use vyasa_db::repo::DocsBundlesRepo;
use vyasa_testkit::{TestDb, TestServer};

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    }
}

/// Writes an unpacked bundle of `engine/<slug>` holding `files` into `dir`, as the unpack leaves it.
fn unpacked(dir: &Path, slug: &str, files: &[(&str, &str)]) -> String {
    let listed: Vec<Value> = files
        .iter()
        .map(|(p, t)| json!({"path": p, "size": t.len(), "sha256": hex::encode(Sha256::digest(t.as_bytes()))}))
        .collect();
    let pages: Vec<Value> = files
        .iter()
        .filter_map(|(p, _)| p.strip_prefix("pages/")?.strip_suffix(".html"))
        .map(|p| json!({"path": if p == "_root" { "" } else { p }, "title": p}))
        .collect();
    let total: usize = files.iter().map(|(_, t)| t.len()).sum();
    let mut m = json!({
        "format": vyasa_core::docs_bundles::manifest::FORMAT, "bundle_id": "", "product": "engine",
        "version": slug.replace('-', "."), "version_slug": slug, "label": slug.replace('-', "."),
        "source": {"repo": "r", "ref": "v", "commit": "c"}, "page_count": pages.len(), "total_bytes": total,
        "pages": pages, "files": listed,
    });
    let id = bundle_id_of(&m).expect("id");
    m["bundle_id"] = json!(id);
    let root = dir.join(&id);
    for (p, t) in files {
        let file = root.join(p);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, t).expect("write");
    }
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_vec(&m).expect("json"),
    )
    .expect("manifest");
    id
}

fn files(slug: &str, with_install: bool) -> Vec<(String, String)> {
    let base = format!("/docs/engine/{slug}");
    let mut out = vec![
        ("pages/_root.html".to_owned(), "<p>root</p>".to_owned()),
        (
            "pages/_root.json".to_owned(),
            json!({"title": "Engine"}).to_string(),
        ),
        ("pages/guides.html".to_owned(), "<p>guides</p>".to_owned()),
        (
            "pages/guides.json".to_owned(),
            json!({"title": "Guides", "breadcrumbs": [{"path": "", "title": "Engine", "url": base}]}).to_string(),
        ),
        (
            "nav/guides.html".to_owned(),
            format!(
                "<nav class=\"vy-docs-nav\"><ul><li><a href=\"{base}/guides\" data-p=\"guides\">Guides</a><ul>\
                 <li><a href=\"{base}/guides/install\" data-p=\"guides/install\">Install</a></li></ul></li></ul></nav>"
            ),
        ),
        (
            "nav/index.json".to_owned(),
            json!({"scopes": [{"scope": "guides", "title": "Guides", "url": format!("{base}/guides")}]})
                .to_string(),
        ),
    ];
    if with_install {
        out.push((
            "pages/guides/install.html".to_owned(),
            "<p>install body</p>".to_owned(),
        ));
        out.push((
            "pages/guides/install.json".to_owned(),
            json!({
                "title": "Install", "excerpt": "How to install",
                "toc": [{"level": 2, "anchor": "#vy-h-1", "text": "One"}, {"level": 2, "anchor": "#vy-h-2", "text": "Two"}],
                "breadcrumbs": [{"path": "", "title": "Engine", "url": base},
                                {"path": "guides", "title": "Guides", "url": format!("{base}/guides")}],
                "pager": {"prev": {"path": "guides", "title": "Guides", "url": format!("{base}/guides")}, "next": null},
                "edit_url": "https://github.com/o/r/edit/main/docs/guides/install.md",
            })
            .to_string(),
        ));
    }
    out
}

fn bundle(dir: &Path, slug: &str, with_install: bool) -> String {
    let owned = files(slug, with_install);
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    unpacked(dir, slug, &borrowed)
}

async fn activate(
    repo: &DocsBundlesRepo,
    cache: &Cache,
    slug: &str,
    id: &str,
    position: i32,
    latest: bool,
) {
    activate_unpacked(
        repo,
        cache,
        &ActivateRequest {
            product: "engine",
            slug,
            bundle_id: id,
            label: None,
            position: Some(position),
            latest,
        },
    )
    .await
    .expect("activates");
}

#[tokio::test]
async fn a_bundled_page_is_themed_versioned_and_revalidated() {
    let db = TestDb::new().await;
    let seeded = common::seed_user(db.pool(), Role::Admin).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path());
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let latest = bundle(dir.path(), "0-4", true);
    let older = bundle(dir.path(), "0-3", true);
    let oldest = bundle(dir.path(), "0-2", false);
    activate(&repo, &cache, "0-4", &latest, 0, true).await;
    activate(&repo, &cache, "0-3", &older, 1, false).await;
    activate(&repo, &cache, "0-2", &oldest, 2, false).await;

    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_DOCS_BUNDLES", "true")
        .env("VYASA_DOCS_CACHE_DIR", dir.path().display().to_string())
        .start();
    let base = server.base();
    let cookie = common::login_cookie(base, &seeded.email, &seeded.password);
    common::install_and_activate_theme(base, &cookie);

    let res = http(ureq::get(&format!("{base}/docs/engine/0-3/guides/install")).call());
    assert_eq!(res.status(), 200);
    let etag = res.header("etag").expect("etag").to_owned();
    assert!(etag.starts_with('"'), "a strong ETag: {etag}");
    let html = res.into_string().expect("body");
    assert!(
        html.contains("class=\"vy-docs\""),
        "the docs layout: {html}"
    );
    assert!(html.contains("<p>install body</p>"));
    assert!(html.contains("<h1 class=\"docs-title\">Install</h1>"));
    assert!(html.contains(
        "data-p=\"guides/install\" class=\"is-current\" aria-current=\"page\">Install</a>"
    ));
    assert!(html.contains("data-p=\"guides\" class=\"is-open\">Guides</a>"));
    assert!(
        html.contains("<strong>0.3</strong>"),
        "the older-version banner"
    );
    assert!(html.contains("href=\"/docs/engine/0-4/guides/install\">Go to 0.4</a>"));
    assert!(
        html.contains("href=\"/docs/engine/0-2\">0.2</a>"),
        "0.2 lacks the page: the switcher links its root"
    );
    assert!(
        html.contains("/docs/engine/0-4/guides/install\">") && html.contains("rel=\"canonical\"")
    );
    assert!(html.contains("Edit this page"));
    assert!(html.contains("docs-toc"));

    let again = http(
        ureq::get(&format!("{base}/docs/engine/0-3/guides/install"))
            .set("If-None-Match", &etag)
            .call(),
    );
    assert_eq!(again.status(), 304);

    let latest_page = http(ureq::get(&format!("{base}/docs/engine/0-4/guides/install")).call())
        .into_string()
        .expect("body");
    assert!(
        !latest_page.contains("docs-banner"),
        "no banner on the latest version"
    );
    assert!(latest_page
        .contains("docs-versions__link is-current\" href=\"/docs/engine/0-4/guides/install\""));
}

/// `files` of `engine/<slug>` with the search corpus the builder writes: one document per page.
fn searchable(dir: &Path, slug: &str) -> String {
    let base = format!("/docs/engine/{slug}");
    let corpus = [
        json!({"id": "", "url": base, "title": "Engine", "headings": [], "body": "root"}),
        json!({"id": "guides", "url": format!("{base}/guides"), "title": "Guides", "headings": [], "body": "guides"}),
        json!({"id": "guides/install", "url": format!("{base}/guides/install"), "title": "Install",
               "headings": ["One"], "body": "Install the wheel with pip, then <start> a session."}),
    ]
    .iter()
    .map(|d| d.to_string() + "\n")
    .collect::<String>();
    let mut owned = files(slug, true);
    owned.push(("search/docs.jsonl".to_owned(), corpus));
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    unpacked(dir, slug, &borrowed)
}

fn status(base: &str) -> Value {
    http(ureq::get(&format!("{base}/api/v1/docs/status")).call())
        .into_json()
        .expect("status json")
}

#[tokio::test]
async fn a_version_is_searched_alone_or_with_the_others_and_the_status_says_so() {
    let db = TestDb::new().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = Cache::new(dir.path());
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let latest = searchable(dir.path(), "0-4");
    let older = searchable(dir.path(), "0-3");
    // No corpus: its index is refused (no document for any of its pages).
    let broken = bundle(dir.path(), "0-2", true);
    activate(&repo, &cache, "0-4", &latest, 0, true).await;
    activate(&repo, &cache, "0-3", &older, 1, false).await;
    activate(&repo, &cache, "0-2", &broken, 2, false).await;

    let server = TestServer::builder(common::BIN, &db)
        .env("VYASA_DOCS_BUNDLES", "true")
        .env("VYASA_DOCS_CACHE_DIR", dir.path().display().to_string())
        .start();
    let base = server.base();

    // The boot builds the indexes in the background.
    let mut report = status(base);
    for _ in 0..300 {
        let settled = report["channels"]
            .as_array()
            .expect("channels")
            .iter()
            .all(|c| c["search"] == "ready" || c["search"] == "failed");
        if settled {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        report = status(base);
    }
    assert_eq!(report["enabled"], true);
    let channels = report["channels"].as_array().expect("channels");
    assert_eq!(channels.len(), 3);
    let by_slug = |s: &str| {
        channels
            .iter()
            .find(|c| c["slug"] == s)
            .unwrap_or_else(|| panic!("channel {s}: {report}"))
    };
    let c = by_slug("0-4");
    assert_eq!(c["product"], "engine");
    assert_eq!(c["bundle_id"], latest.as_str());
    assert_eq!(c["commit"], "c");
    assert_eq!(c["pages"], 3);
    assert_eq!(c["latest"], true);
    assert_eq!(c["unpacked"], true);
    assert_eq!(c["unpacking"], false);
    assert_eq!(c["search"], "ready", "{report}");
    assert_eq!(by_slug("0-3")["search"], "ready");
    assert_eq!(by_slug("0-2")["search"], "failed");

    let res = http(
        ureq::get(&format!(
            "{base}/docs/engine/0-4/_search?q=install&format=json"
        ))
        .call(),
    );
    assert_eq!(res.status(), 200);
    let found: Value = res.into_json().expect("json");
    assert_eq!(found["format"], "vyasa-docs-search/1");
    assert_eq!(found["version"], "0-4");
    assert_eq!(found["commit"], "c");
    let results = found["results"].as_array().expect("results");
    assert_eq!(results.len(), 1, "{found}");
    assert_eq!(results[0]["url"], "/docs/engine/0-4/guides/install");
    assert_eq!(results[0]["version"], "0-4");

    let all: Value = http(
        ureq::get(&format!("{base}/docs/engine/0-4/_search?q=install&all=1"))
            .set("Accept", "application/json")
            .call(),
    )
    .into_json()
    .expect("json");
    let mut versions: Vec<&str> = all["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|r| r["version"].as_str().expect("version"))
        .collect();
    versions.sort_unstable();
    assert_eq!(versions, ["0-3", "0-4"], "{all}");

    let page = http(ureq::get(&format!("{base}/docs/engine/0-3/_search?q=start")).call());
    assert_eq!(page.status(), 200);
    assert_eq!(page.header("cache-control"), Some("no-store"));
    let html = page.into_string().expect("html");
    assert!(html.contains("class=\"docs-search\""), "{html}");
    assert!(
        html.contains("href=\"/docs/engine/0-3/guides/install\">Install</a>"),
        "{html}"
    );
    assert!(
        html.contains("&lt;<mark>start</mark>&gt;"),
        "escaped body, marked word: {html}"
    );
    assert!(
        html.contains("noindex"),
        "a result page is not indexed: {html}"
    );

    let long = "a".repeat(257);
    let res = http(
        ureq::get(&format!(
            "{base}/docs/engine/0-4/_search?q={long}&format=json"
        ))
        .call(),
    );
    assert_eq!(res.status(), 400);

    let res = http(ureq::get(&format!("{base}/docs/engine/0-2/_search?q=install")).call());
    assert_eq!(res.status(), 503);
    assert_eq!(res.header("retry-after"), Some("10"));

    // Not a bundle address: the site answers, and `_search` of a product without channels is not taken.
    let res = http(ureq::get(&format!("{base}/docs/other/0-1/_search?q=x")).call());
    assert_eq!(res.status(), 404);
}

#[tokio::test]
async fn the_status_of_a_site_without_docs_bundles() {
    let db = TestDb::new().await;
    let server = TestServer::builder(common::BIN, &db).start();
    let report = status(server.base());
    assert_eq!(report, json!({"enabled": false, "channels": []}));
}
