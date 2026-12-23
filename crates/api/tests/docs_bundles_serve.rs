//! Docs bundles on a running server (`VYASA_DOCS_BUNDLES`): a bundled page in the theme's docs layout, with the
//! sidebar marked, the switcher and older-version banner built from the channels, a canonical to the latest version's
//! page, and a strong ETag answered with `304`; the version search (`_search`) and `GET /api/v1/docs/status`.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};
use vyasa_core::docs_bundles::test_bundle;
use vyasa_core::docs_bundles::unpack::unpack;
use vyasa_core::docs_bundles::warm::storage_path;
use vyasa_core::docs_bundles::{activate_unpacked, ActivateRequest, Cache};
use vyasa_core::media::{LocalFsBackend, StorageBackend};
use vyasa_db::models::Role;
use vyasa_db::repo::DocsBundlesRepo;
use vyasa_testkit::{TestDb, TestServer};

fn http(r: Result<ureq::Response, ureq::Error>) -> ureq::Response {
    match r {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    }
}

/// A site's docs folders: the cache the server reads and the media storage it fetches archives from.
struct Dirs {
    cache: tempfile::TempDir,
    media: tempfile::TempDir,
}

impl Dirs {
    fn new() -> Self {
        Self {
            cache: tempfile::tempdir().expect("tempdir"),
            media: tempfile::tempdir().expect("tempdir"),
        }
    }

    fn cache(&self) -> Arc<Cache> {
        Arc::new(Cache::new(self.cache.path()))
    }

    fn storage(&self) -> LocalFsBackend {
        LocalFsBackend::new(self.media.path())
    }
}

/// Packs a bundle of `engine/<slug>` holding `files`, unpacks it into `cache` and stores its archive in `dirs`' media
/// storage; returns its id.
async fn stored(dirs: &Dirs, cache: &Path, slug: &str, files: &[(&str, &str)]) -> String {
    let (id, bytes) = test_bundle::bundle(slug, files);
    unpack(bytes.as_slice(), cache, Some(&id)).expect("unpacks");
    dirs.storage()
        .put(&storage_path(&id), &bytes)
        .await
        .expect("put");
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
                "<nav class=\"vy-docs-nav\"><ul><li><a href=\"{base}/guides\" rel=\"noopener noreferrer\" data-p=\"guides\">Guides</a><ul>\
                 <li><a href=\"{base}/guides/install\" rel=\"noopener noreferrer\" data-p=\"guides/install\">Install</a></li></ul></li></ul></nav>"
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

async fn bundle(dirs: &Dirs, slug: &str, with_install: bool) -> String {
    let owned = files(slug, with_install);
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    stored(dirs, dirs.cache.path(), slug, &borrowed).await
}

/// Activates `id` on `engine/<slug>` from `cache` (where it is unpacked), labelled with the dotted version.
async fn activate_from(
    repo: &DocsBundlesRepo,
    dirs: &Dirs,
    cache: &Arc<Cache>,
    slug: &str,
    id: &str,
    position: i32,
    latest: bool,
) {
    let label = slug.replace('-', ".");
    activate_unpacked(
        repo,
        cache,
        &dirs.storage(),
        &ActivateRequest {
            product: "engine",
            slug,
            bundle_id: id,
            label: Some(&label),
            position: Some(position),
            latest,
        },
        vyasa_db::repo::ActivationGate::Force,
        &vyasa_themes::sanitize_docs_html,
    )
    .await
    .expect("activates");
}

async fn activate(
    repo: &DocsBundlesRepo,
    dirs: &Dirs,
    slug: &str,
    id: &str,
    position: i32,
    latest: bool,
) {
    activate_from(repo, dirs, &dirs.cache(), slug, id, position, latest).await;
}

/// A server on `db` with docs bundles on, reading `dirs`.
fn docs_server(db: &TestDb, dirs: &Dirs) -> TestServer {
    TestServer::builder(common::BIN, db)
        .env("VYASA_DOCS_BUNDLES", "true")
        .env(
            "VYASA_DOCS_CACHE_DIR",
            dirs.cache.path().display().to_string(),
        )
        .env("VYASA_MEDIA_DIR", dirs.media.path().display().to_string())
        .start()
}

/// Runs `vyasa docs activate engine/<slug> <id>` against `db` and `dirs`; success and stderr.
fn cli_activate(db: &TestDb, dirs: &Dirs, slug: &str, id: &str) -> (bool, String) {
    let out = std::process::Command::new(common::BIN)
        .args(["docs", "activate", &format!("engine/{slug}"), id])
        .env("VYASA_DATABASE_URL", db.url())
        .env("VYASA_DOCS_BUNDLES", "true")
        .env(
            "VYASA_DOCS_CACHE_DIR",
            dirs.cache.path().display().to_string(),
        )
        .env("VYASA_MEDIA_DIR", dirs.media.path().display().to_string())
        .output()
        .expect("run the binary");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[tokio::test]
async fn the_cli_activation_refuses_html_the_sanitizer_would_change() {
    let db = TestDb::new().await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let dirs = Dirs::new();

    // CI built it with an event handler in a page; an operator unpacked it by hand.
    let bad = stored(
        &dirs,
        dirs.cache.path(),
        "0-8",
        &[
            ("pages/_root.html", "<p>root</p>"),
            ("pages/_root.json", r#"{"title":"Root"}"#),
            (
                "pages/x.html",
                "<p><img src=\"x\" onerror=\"alert(1)\"></p>",
            ),
            ("pages/x.json", r#"{"title":"X"}"#),
        ],
    )
    .await;
    let (ok, err) = cli_activate(&db, &dirs, "0-8", &bad);
    assert!(!ok, "an unsanitary bundle must not be served");
    assert!(err.contains("pages/x.html"), "{err}");
    assert!(
        repo.bundle(&bad).await.unwrap().is_none(),
        "nothing recorded"
    );
    let (_, channels) = repo.channels_at_version().await.unwrap();
    assert!(channels.is_empty(), "no channel created for it");

    // An import whose verify stopped after the unpack left it `uploaded`: the CLI checks it before serving it too.
    record(&repo, &bad, "0-8", "uploaded").await;
    assert!(!cli_activate(&db, &dirs, "0-8", &bad).0);
    assert_eq!(repo.bundle(&bad).await.unwrap().unwrap().state, "uploaded");

    // A clean `uploaded` bundle passes the sanitizer here, becomes `verified`, then serves.
    let good = stored(
        &dirs,
        dirs.cache.path(),
        "0-9",
        &[
            ("pages/_root.html", "<p>root</p>"),
            ("pages/_root.json", r#"{"title":"Root"}"#),
        ],
    )
    .await;
    record(&repo, &good, "0-9", "uploaded").await;
    let (ok, err) = cli_activate(&db, &dirs, "0-9", &good);
    assert!(ok, "{err}");
    assert_eq!(repo.bundle(&good).await.unwrap().unwrap().state, "active");
}

#[tokio::test]
async fn a_bundled_page_is_themed_versioned_and_revalidated() {
    let db = TestDb::new().await;
    let seeded = common::seed_user(db.pool(), Role::Admin).await;
    let dirs = Dirs::new();
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let latest = bundle(&dirs, "0-4", true).await;
    let older = bundle(&dirs, "0-3", true).await;
    let oldest = bundle(&dirs, "0-2", false).await;
    activate(&repo, &dirs, "0-4", &latest, 0, true).await;
    activate(&repo, &dirs, "0-3", &older, 1, false).await;
    activate(&repo, &dirs, "0-2", &oldest, 2, false).await;

    let server = docs_server(&db, &dirs);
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

/// `files` of `engine/<slug>` with the search corpus the builder writes: one document per page. `guides` is `noindex`.
async fn searchable(dirs: &Dirs, slug: &str) -> String {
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
    for (path, text) in &mut owned {
        if path == "pages/guides.json" {
            *text = json!({"title": "Guides", "noindex": true}).to_string();
        }
    }
    let borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    stored(dirs, dirs.cache.path(), slug, &borrowed).await
}

fn status(base: &str) -> Value {
    http(ureq::get(&format!("{base}/api/v1/docs/status")).call())
        .into_json()
        .expect("status json")
}

#[tokio::test]
async fn a_version_is_searched_alone_or_with_the_others_and_the_status_says_so() {
    let db = TestDb::new().await;
    let dirs = Dirs::new();
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let latest = searchable(&dirs, "0-4").await;
    let older = searchable(&dirs, "0-3").await;
    // No corpus: its index is refused (no document for any of its pages).
    let broken = bundle(&dirs, "0-2", true).await;
    activate(&repo, &dirs, "0-4", &latest, 0, true).await;
    activate(&repo, &dirs, "0-3", &older, 1, false).await;
    activate(&repo, &dirs, "0-2", &broken, 2, false).await;

    let server = docs_server(&db, &dirs);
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

    // The author marked `guides` noindex: it is served, and no search offers it.
    let hidden: Value = http(
        ureq::get(&format!(
            "{base}/docs/engine/0-4/_search?q=guides&format=json"
        ))
        .call(),
    )
    .into_json()
    .expect("json");
    assert_eq!(hidden["results"], json!([]), "{hidden}");
    let served = http(ureq::get(&format!("{base}/docs/engine/0-4/guides")).call());
    assert_eq!(served.status(), 200);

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

    // A failed index is not "being built": no `Retry-After` for a search box to loop on.
    let res = http(ureq::get(&format!("{base}/docs/engine/0-2/_search?q=install")).call());
    assert_eq!(res.status(), 503);
    assert_eq!(res.header("retry-after"), None);
    assert!(res.into_string().expect("body").contains("not available"));
    // A value the site's entry route refuses does not break a bundle's search.
    let res = http(
        ureq::get(&format!(
            "{base}/docs/engine/0-4/_search?q=install&page=x&format=json"
        ))
        .call(),
    );
    assert_eq!(res.status(), 200);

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

/// Status, content type, location and body of `GET base+path` (no redirect following).
fn answer(base: &str, path: &str) -> (u16, Option<String>, Option<String>, String) {
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let r = http(agent.get(&format!("{base}{path}")).call());
    let kind = r.header("content-type").map(str::to_owned);
    let location = r.header("location").map(str::to_owned);
    // Pages name the server's own origin (canonical, og:url): the same page on two servers differs only there.
    let code = r.status();
    let body = r.into_string().expect("body").replace(base, "ORIGIN");
    (code, kind, location, body)
}

/// A `docs`-typed entry tree on the site: `engine` > `0-3` > `install`.
fn docs_entries(base: &str, cookie: &str) {
    let call = |path: &str, body: Value| {
        let r = http(
            ureq::post(&format!("{base}{path}"))
                .set("cookie", cookie)
                .send_json(body),
        );
        let status = r.status();
        let v: Value = r.into_json().expect("json");
        assert_eq!(status, 201, "{path}: {v}");
        v
    };
    call(
        "/api/v1/content-types",
        json!({"slug": "docs", "singular": "Doc", "plural": "Docs", "hierarchical": true}),
    );
    let doc = |t: &str| json!({"schema_version": 1, "blocks": [{"kind": "paragraph", "attrs": {"text": t}}]});
    let mut parent: Option<Value> = None;
    for (slug, title) in [
        ("engine", "Engine site page"),
        ("0-3", "Engine 0.3 site page"),
        ("install", "Install site page"),
    ] {
        let mut body = json!({"type": "docs", "title": title, "slug": slug, "status": "published", "content": doc(title)});
        if let Some(p) = &parent {
            body["parent_id"] = p.clone();
        }
        parent = Some(call("/api/v1/posts", body)["id"].clone());
    }
}

/// The addresses the docs routes take, an existing site entry and a missing one among them.
const SITE_PATHS: &[&str] = &[
    "/docs/engine",
    "/docs/engine/",
    "/docs/engine/0-3",
    "/docs/engine/0-3/",
    "/docs/engine/0-3/install",
    "/docs/engine/0-3/install?page=2",
    // A query the entry route refuses: the hand-off gives the answer the site's route gives it.
    "/docs/engine/0-3/install?page=x",
    "/docs/engine/0-3/nope",
    "/docs/engine/0-3/guides/install",
];

/// Every [`SITE_PATHS`] answer of `on` equals the one of `off`.
fn same_answers(off: &str, on: &str, when: &str) {
    for path in SITE_PATHS {
        let want = answer(off, path);
        let got = answer(on, path);
        assert_eq!(
            got, want,
            "{path} ({when}): the flag must not change the site's answer"
        );
    }
}

#[tokio::test]
async fn the_flag_hands_off_until_a_bundle_is_here_then_serves_and_redirects() {
    let db = TestDb::new().await;
    let seeded = common::seed_user(db.pool(), Role::Admin).await;
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let dirs = Dirs::new();
    let off = TestServer::builder(common::BIN, &db)
        .env("VYASA_MEDIA_DIR", dirs.media.path().display().to_string())
        .start();
    let cookie = common::login_cookie(off.base(), &seeded.email, &seeded.password);
    common::install_and_activate_theme(off.base(), &cookie);
    docs_entries(off.base(), &cookie);
    // Started after the type exists: a server reads the content types at boot.
    let on = docs_server(&db, &dirs);
    assert_eq!(
        answer(off.base(), "/docs/engine/0-3/install").0,
        200,
        "the site entry exists"
    );
    assert_eq!(answer(off.base(), "/docs/engine/0-3/nope").0, 404);

    // (a) No channel.
    same_answers(off.base(), on.base(), "no channel");

    // (b) An inactive channel.
    repo.upsert_channel("engine", "0-3", "0.3", 0, true)
        .await
        .unwrap();
    same_answers(off.base(), on.base(), "an inactive channel");

    // (c) Active, but its bundle is only in storage: activated from another node's cache.
    let elsewhere = tempfile::tempdir().expect("tempdir");
    let owned = files("0-3", true);
    let mut borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    borrowed.push(("assets/ab12.png", "png bytes"));
    let id = stored(&dirs, elsewhere.path(), "0-3", &borrowed).await;
    let elsewhere_cache = Arc::new(Cache::new(elsewhere.path()));
    activate_from(&repo, &dirs, &elsewhere_cache, "0-3", &id, 0, true).await;
    let first = answer(on.base(), "/docs/engine/0-3/install");
    assert_eq!(
        first,
        answer(off.base(), "/docs/engine/0-3/install"),
        "a cold bundle: the site answers"
    );
    let mut unpacked = false;
    for _ in 0..300 {
        let report = status(on.base());
        unpacked = report["channels"][0]["unpacked"] == true;
        if unpacked {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(
        unpacked,
        "the first request unpacked the bundle from storage"
    );
    let (code, _, _, html) = answer(on.base(), "/docs/engine/0-3/guides/install");
    assert_eq!(code, 200);
    assert!(
        html.contains("<p>install body</p>"),
        "the bundle's page: {html}"
    );

    // (d) Redirects keep the query; an asset has its type and is immutable.
    let (code, _, location, _) = answer(on.base(), "/docs/engine?x=1");
    assert_eq!(
        (code, location.as_deref()),
        (302, Some("/docs/engine/0-3?x=1"))
    );
    let (code, _, location, _) = answer(on.base(), "/docs/engine/");
    assert_eq!((code, location.as_deref()), (302, Some("/docs/engine/0-3")));
    let (code, _, location, _) = answer(on.base(), "/docs/engine/0-3/");
    assert_eq!((code, location.as_deref()), (301, Some("/docs/engine/0-3")));
    let (code, _, location, _) = answer(on.base(), "/docs/engine/0-3/guides/install/?a=b");
    assert_eq!(
        (code, location.as_deref()),
        (301, Some("/docs/engine/0-3/guides/install?a=b"))
    );
    let (code, _, location, _) = answer(on.base(), "/docs/engine/0-3/a%3Fb/");
    assert_eq!(
        (code, location.as_deref()),
        (301, Some("/docs/engine/0-3/a%3Fb"))
    );
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let asset = http(
        agent
            .get(&format!("{}/docs/engine/0-3/_assets/ab12.png", on.base()))
            .call(),
    );
    assert_eq!(asset.status(), 200);
    assert_eq!(asset.header("content-type"), Some("image/png"));
    assert_eq!(
        asset.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );
}

/// Closes `db` to new connections and ends every session on it, so the server's pool can neither use a connection
/// nor open one; the test's own pool is closed too.
async fn cut_off(db: &TestDb) {
    use sqlx::Connection as _;
    // From the admin database: Postgres refuses to close the database a session is on.
    let admin_url = std::env::var("VYASA_TEST_DATABASE_URL").expect("admin url");
    let mut admin = sqlx::PgConnection::connect(&admin_url)
        .await
        .expect("admin connection");
    sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"ALTER DATABASE "{}" WITH ALLOW_CONNECTIONS false"#,
        db.name()
    )))
    .execute(&mut admin)
    .await
    .expect("no new connections");
    sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1")
        .bind(db.name())
        .execute(&mut admin)
        .await
        .expect("sessions ended");
    db.pool().close().await;
}

#[tokio::test]
async fn a_page_served_once_stays_up_while_the_database_is_down() {
    let db = TestDb::new().await;
    let seeded = common::seed_user(db.pool(), Role::Admin).await;
    let dirs = Dirs::new();
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let id = bundle(&dirs, "0-3", true).await;
    activate(&repo, &dirs, "0-3", &id, 0, true).await;
    let server = docs_server(&db, &dirs);
    let base = server.base();
    let cookie = common::login_cookie(base, &seeded.email, &seeded.password);
    common::install_and_activate_theme(base, &cookie);
    let url = format!("{base}/docs/engine/0-3/guides/install");
    let first = http(ureq::get(&url).call());
    assert_eq!(first.status(), 200);
    let etag = first.header("etag").expect("etag").to_owned();

    cut_off(&db).await;
    for _ in 0..3 {
        let started = std::time::Instant::now();
        let res = http(ureq::get(&url).call());
        let took = started.elapsed();
        assert_eq!(res.status(), 200, "served from the held map and theme");
        assert_eq!(res.header("etag"), Some(etag.as_str()), "the cached page");
        assert!(
            took < std::time::Duration::from_secs(1),
            "within a second: {took:?}"
        );
    }
}

/// Records `id` (an `engine/<slug>` bundle) in `state`, as the import and verify leave it.
async fn record(repo: &DocsBundlesRepo, id: &str, slug: &str, state: &str) {
    repo.insert_bundle(&vyasa_db::repo::docs_bundles::NewDocsBundle {
        bundle_id: id,
        product: "engine",
        version: &slug.replace('-', "."),
        source_commit: "c",
        page_count: 3,
        bytes: 1,
        state,
    })
    .await
    .expect("recorded");
}

fn mint(base: &str, cookie: &str, id: &str) -> (u16, Value) {
    let res = http(
        ureq::post(&format!("{base}/api/v1/docs/bundles/{id}/preview-token"))
            .set("cookie", cookie)
            .call(),
    );
    (res.status(), res.into_json().unwrap_or(Value::Null))
}

#[tokio::test]
async fn a_verified_bundle_is_previewed_by_a_publisher_or_its_token_only() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let editor = common::seed_user(db.pool(), Role::Editor).await;
    let dirs = Dirs::new();
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let live = bundle(&dirs, "0-4", true).await;
    activate(&repo, &dirs, "0-4", &live, 0, true).await;
    let owned = files("0-5", true);
    let mut borrowed: Vec<(&str, &str)> = owned
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    borrowed.push(("assets/ab12.png", "png bytes"));
    let next = stored(&dirs, dirs.cache.path(), "0-5", &borrowed).await;
    record(&repo, &next, "0-5", "verified").await;
    let unchecked = bundle(&dirs, "0-6", true).await;
    record(&repo, &unchecked, "0-6", "uploaded").await;
    let elsewhere = "ab".repeat(32);
    record(&repo, &elsewhere, "0-7", "verified").await;

    let server = docs_server(&db, &dirs);
    let base = server.base();
    let admin_cookie = common::login_cookie(base, &admin.email, &admin.password);
    let editor_cookie = common::login_cookie(base, &editor.email, &editor.password);
    common::install_and_activate_theme(base, &admin_cookie);
    let page = format!("{base}/docs/_preview/{next}/guides/install");
    let no_redirects = ureq::AgentBuilder::new().redirects(0).build();

    // No credential, an editor's session: closed, before anything is looked up.
    let res = http(ureq::get(&page).call());
    assert_eq!(res.status(), 403);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(
        http(ureq::get(&page).set("cookie", &editor_cookie).call()).status(),
        403
    );

    // A publisher's session: the page in the docs layout, links moved below the preview, never cached or indexed.
    let res = http(ureq::get(&page).set("cookie", &admin_cookie).call());
    assert_eq!(res.status(), 200);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("x-robots-tag"), Some("noindex"));
    let html = res.into_string().expect("body");
    assert!(html.contains("<p>install body</p>"), "{html}");
    let root = format!("/docs/_preview/{next}");
    assert!(html.contains(&format!(
        "href=\"{root}/guides/install\" rel=\"noopener noreferrer\" data-p=\"guides/install\" class=\"is-current\""
    )));
    assert!(
        html.contains(&format!("href=\"{root}/guides\"")),
        "pager and crumbs"
    );
    assert!(
        !html.contains("/docs/engine/0-5"),
        "no link to the channel address"
    );
    assert!(!html.contains("docs-banner") && !html.contains("docs-versions"));
    assert!(
        !html.contains("/docs/engine/0-4"),
        "no canonical or switcher link to the live version"
    );
    assert!(html.contains("noindex"), "the robots meta");
    // An asset of the preview: private and noindex as well.
    let res = http(
        ureq::get(&format!("{base}/docs/_preview/{next}/_assets/ab12.png"))
            .set("cookie", &admin_cookie)
            .call(),
    );
    assert_eq!(res.status(), 200);
    assert_eq!(res.header("cache-control"), Some("private, no-store"));
    assert_eq!(res.header("x-robots-tag"), Some("noindex"));

    // `/` forms move to the canonical preview address; `_search` is not served here.
    let res = http(
        no_redirects
            .get(&format!("{base}{root}/"))
            .set("cookie", &admin_cookie)
            .call(),
    );
    assert_eq!(res.status(), 302);
    assert_eq!(res.header("location"), Some(root.as_str()));
    let res = http(
        no_redirects
            .get(&format!("{page}/"))
            .set("cookie", &admin_cookie)
            .call(),
    );
    assert_eq!(
        res.header("location"),
        Some(format!("{root}/guides/install").as_str())
    );
    let res = http(
        ureq::get(&format!("{base}{root}/_search?q=x"))
            .set("cookie", &admin_cookie)
            .call(),
    );
    assert_eq!(res.status(), 404);

    // Not on a channel, so the public address is not the bundle's.
    let public = http(ureq::get(&format!("{base}/docs/engine/0-5/guides/install")).call());
    assert!(!public.into_string().expect("body").contains("install body"));

    // A token: minted by a publisher only, for a bundle whose HTML passed verify.
    assert_eq!(mint(base, &editor_cookie, &next).0, 403);
    assert_eq!(
        mint(base, &admin_cookie, &unchecked).0,
        404,
        "uploaded: not verified yet"
    );
    assert_eq!(mint(base, &admin_cookie, "not-an-id").0, 404);
    let (status, body) = mint(base, &admin_cookie, &next);
    assert_eq!(status, 200, "{body}");
    let token = body["token"].as_str().expect("token").to_owned();
    assert_eq!(body["url"], json!(format!("{root}?token={token}")));
    // The minted bearer credential is audited (only the one that was minted: the refusals above wrote nothing).
    let target = format!("docs-bundle:{next}");
    let mut audited: Vec<(String, Value)> = Vec::new();
    for _ in 0..50 {
        audited = sqlx::query_as(
            "SELECT target, detail FROM audit_log WHERE action = 'docs.preview_token'",
        )
        .fetch_all(db.pool())
        .await
        .expect("audit");
        if !audited.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(audited.len(), 1, "{audited:?}");
    assert_eq!(audited[0].0, target);
    assert_eq!(audited[0].1["expires_at"], body["expires_at"]);

    // `?token=` opens the bundle and sets the cookie for its preview path; the cookie alone then opens it.
    let res = http(ureq::get(&format!("{page}?token={token}")).call());
    assert_eq!(res.status(), 200);
    let set = res.header("set-cookie").expect("set-cookie").to_owned();
    assert!(
        set.starts_with(&format!(
            "vy_docs_preview={token}; Path={root}; HttpOnly; SameSite=Lax"
        )),
        "{set}"
    );
    let cookie = format!("vy_docs_preview={token}");
    assert_eq!(
        http(ureq::get(&page).set("cookie", &cookie).call()).status(),
        200
    );
    // Not another bundle's preview, by query or by cookie; a bad token is refused even to a publisher.
    let other = format!("{base}/docs/_preview/{live}");
    assert_eq!(
        http(ureq::get(&format!("{other}?token={token}")).call()).status(),
        403
    );
    assert_eq!(
        http(ureq::get(&other).set("cookie", &cookie).call()).status(),
        403
    );
    assert_eq!(
        http(
            ureq::get(&format!("{other}?token=x.y"))
                .set("cookie", &admin_cookie)
                .call()
        )
        .status(),
        403
    );

    // An uploaded bundle is never shown; a verified one not on this node is unpacked first.
    let res = http(
        ureq::get(&format!("{base}/docs/_preview/{unchecked}"))
            .set("cookie", &admin_cookie)
            .call(),
    );
    assert_eq!(res.status(), 404);
    let res = http(
        ureq::get(&format!("{base}/docs/_preview/{elsewhere}"))
            .set("cookie", &admin_cookie)
            .call(),
    );
    assert_eq!(res.status(), 503);
    assert_eq!(res.header("retry-after"), Some("10"));
}

/// Records an unpacked bundle of `engine/0-3` as having passed the check.
async fn checked(repo: &DocsBundlesRepo, id: &str) {
    repo.insert_bundle(&vyasa_db::repo::NewDocsBundle {
        bundle_id: id,
        product: "engine",
        version: "0.3",
        source_commit: "c",
        page_count: 3,
        bytes: 1,
        state: "checked",
    })
    .await
    .expect("record");
}

/// `POST /api/v1/docs/bundles/{id}/activate` as `cookie`: the status and the JSON body.
fn activate_route(base: &str, cookie: &str, id: &str) -> (u16, Value) {
    let res = http(
        ureq::post(&format!("{base}/api/v1/docs/bundles/{id}/activate"))
            .set("cookie", cookie)
            .send_json(json!({"latest": true})),
    );
    (res.status(), res.into_json().expect("json"))
}

#[tokio::test]
async fn an_activation_is_probed_live_and_a_folder_changed_on_disk_is_refused_before_the_switch() {
    let db = TestDb::new().await;
    let seeded = common::seed_user(db.pool(), Role::Admin).await;
    let dirs = Dirs::new();
    let repo = DocsBundlesRepo::new(db.pool().clone());
    let good = searchable(&dirs, "0-3").await;
    // The same version with one page changed, then lost from this node's disk after its check. (A probe that fails
    // after the switch, and the switch back, are tested in `docs_activate`: a bundle that passes the file check
    // renders here.)
    let broken = {
        let mut owned = files("0-3", true);
        owned[2].1 = "<p>guides, second build</p>".to_owned();
        owned.push((
            "search/docs.jsonl".to_owned(),
            [
                json!({"id": "", "url": "/docs/engine/0-3", "title": "Engine", "headings": [], "body": "root"}),
                json!({"id": "guides", "url": "/docs/engine/0-3/guides", "title": "Guides", "headings": [], "body": "guides"}),
                json!({"id": "guides/install", "url": "/docs/engine/0-3/guides/install", "title": "Install", "headings": [], "body": "install"}),
            ]
            .iter()
            .map(|d| d.to_string() + "\n")
            .collect(),
        ));
        let borrowed: Vec<(&str, &str)> = owned
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        stored(&dirs, dirs.cache.path(), "0-3", &borrowed).await
    };
    assert_ne!(good, broken);
    std::fs::remove_file(dirs.cache.path().join(&broken).join("pages/guides.html"))
        .expect("lose a page");
    checked(&repo, &good).await;
    checked(&repo, &broken).await;

    let server = docs_server(&db, &dirs);
    let base = server.base();
    let cookie = common::login_cookie(base, &seeded.email, &seeded.password);
    common::install_and_activate_theme(base, &cookie);

    let (code, body) = activate_route(base, &cookie, &good);
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["activated"], true);
    assert_eq!(body["probed_pages"], 3, "the root and both pages: {body}");

    // The folder no longer matches its manifest: refused by the file check, the channel never switched.
    let (code, body) = activate_route(base, &cookie, &broken);
    assert_eq!(code, 409, "{body}");
    let message = body["message"].as_str().expect("message");
    assert!(message.contains("in the manifest"), "{message}");
    let channel = status(base)["channels"][0].clone();
    assert_eq!(
        channel["bundle_id"],
        good.as_str(),
        "still the first bundle: {channel}"
    );
    let res = http(ureq::get(&format!("{base}/docs/engine/0-3/guides")).call());
    assert_eq!(res.status(), 200);
    assert!(res.into_string().expect("body").contains("<p>guides</p>"));
}
