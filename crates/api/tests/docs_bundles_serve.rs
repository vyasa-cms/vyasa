//! Docs bundles on a running server (`VYASA_DOCS_BUNDLES`): a bundled page in the theme's docs layout, with the
//! sidebar marked, the switcher and older-version banner built from the channels, a canonical to the latest version's
//! page, and a strong ETag answered with `304`.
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
