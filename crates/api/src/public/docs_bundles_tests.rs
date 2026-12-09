//! [`decide`] per route (`/docs/{product}`, the version root with and without `/`, a page below it) for each
//! channel state: none, inactive, frozen, active (and active but not unpacked on this node).

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vyasa_core::docs_bundles::manifest::bundle_id_of;
use vyasa_db::repo::docs_bundles::DocsChannelRow;

use super::*;

const FILES: &[(&str, &str)] = &[
    ("pages/_root.html", "<p>root</p>"),
    ("pages/_root.json", r#"{"title":"Engine 0.3"}"#),
    ("pages/guides/install.html", "<p>install</p>"),
    ("pages/guides/install.json", r#"{"title":"Install <it>"}"#),
    ("redirects.json", r#"{"setup":"guides/install","home":""}"#),
    ("assets/ab12.png", "png"),
];

/// Writes an unpacked bundle of `engine/<slug>` with `files` into `dir`, as the unpack leaves it; returns its id.
fn unpacked(dir: &std::path::Path, slug: &str, files: &[(&str, &str)]) -> String {
    let listed: Vec<Value> = files
        .iter()
        .map(|(p, t)| json!({"path": p, "size": t.len(), "sha256": hex::encode(Sha256::digest(t.as_bytes()))}))
        .collect();
    let pages: Vec<Value> = files
        .iter()
        .filter_map(|(p, _)| p.strip_prefix("pages/")?.strip_suffix(".html"))
        .map(|p| json!({"path": if p == "_root" { "" } else { p }, "title": p}))
        .collect();
    let mut manifest = json!({
        "format": "vyasa-docs-bundle/2", "bundle_id": "", "product": "engine", "version": slug.replace('-', "."),
        "version_slug": slug, "label": slug, "source": {"repo": "r", "ref": "v", "commit": "c"},
        "page_count": pages.len(), "total_bytes": files.iter().map(|(_, t)| t.len()).sum::<usize>(),
        "pages": pages, "files": listed,
    });
    let id = bundle_id_of(&manifest).expect("object");
    manifest["bundle_id"] = json!(id);
    let root = dir.join(&id);
    for (p, t) in files {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, t).expect("write");
    }
    std::fs::write(
        root.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest).expect("json"),
    )
    .expect("write manifest");
    id
}

fn row(slug: &str, latest: bool, active: Option<&str>, frozen: bool) -> DocsChannelRow {
    DocsChannelRow {
        product: "engine".into(),
        slug: slug.into(),
        label: slug.into(),
        position: 1,
        latest,
        active_bundle: active.map(Into::into),
        previous_bundle: None,
        frozen,
    }
}

/// The four channel states plus a cold one, over one unpacked bundle.
struct World {
    _dir: tempfile::TempDir,
    cache: Cache,
    map: ChannelMap,
    id: String,
}

fn world(rows: impl FnOnce(&str) -> Vec<DocsChannelRow>) -> World {
    let dir = tempfile::tempdir().expect("tempdir");
    let id = unpacked(dir.path(), "0-3", FILES);
    let map = ChannelMap::from_rows(1, rows(&id));
    World {
        cache: Cache::new(dir.path()),
        _dir: dir,
        map,
        id,
    }
}

fn at(w: &World, slug: Option<&str>, path: &str, trailing: bool) -> Decision {
    decide(
        &w.map,
        &w.cache,
        Address {
            product: "engine",
            slug,
            path,
            trailing,
        },
    )
    .expect("decides")
}

/// The four routes, for a state with no bundle to serve: each hands off.
fn hands_off_everywhere(w: &World, slug: &str) {
    for (s, path, trailing) in [
        (Some(slug), "", false),
        (Some(slug), "", true),
        (Some(slug), "guides/install", false),
        (Some(slug), "guides/install/", false),
        (Some(slug), "_assets/ab12.png", false),
    ] {
        assert!(
            matches!(at(w, s, path, trailing), Decision::HandOff),
            "{slug} {path:?} {trailing}"
        );
    }
}

#[test]
fn no_channel_hands_off() {
    let w = world(|_| Vec::new());
    assert!(matches!(at(&w, None, "", false), Decision::HandOff));
    hands_off_everywhere(&w, "0-3");
    // Another product's channel is not this one's.
    let w = world(|id| {
        let mut r = row("0-3", true, Some(id), false);
        r.product = "other".into();
        vec![r]
    });
    assert!(matches!(at(&w, None, "", false), Decision::HandOff));
    hands_off_everywhere(&w, "0-3");
}

#[test]
fn an_inactive_channel_hands_off() {
    let w = world(|_| vec![row("0-3", true, None, false)]);
    assert!(matches!(at(&w, None, "", false), Decision::HandOff));
    hands_off_everywhere(&w, "0-3");
}

#[test]
fn a_frozen_inactive_channel_hands_off() {
    let w = world(|_| vec![row("0-3", true, None, true)]);
    assert!(matches!(at(&w, None, "", false), Decision::HandOff));
    hands_off_everywhere(&w, "0-3");
}

/// Every route of an active channel: frozen or not, it serves its bundle.
fn serves_everywhere(w: &World) {
    assert!(matches!(at(w, None, "", false), Decision::Found(to) if to == "/docs/engine/0-3"));
    let Decision::Page {
        slug, path, page, ..
    } = at(w, Some("0-3"), "", false)
    else {
        panic!("the version root is a page");
    };
    assert_eq!((slug.as_str(), path.as_str()), ("0-3", ""));
    assert_eq!(page.html, "<p>root</p>");
    assert!(
        matches!(at(w, Some("0-3"), "", true), Decision::Moved(to) if to == "/docs/engine/0-3")
    );
    let Decision::Page { page, .. } = at(w, Some("0-3"), "guides/install", false) else {
        panic!("a page");
    };
    assert_eq!(page.meta["title"], "Install <it>");
    for (path, to) in [
        ("guides/install/", "/docs/engine/0-3/guides/install"),
        ("guides/install//", "/docs/engine/0-3/guides/install"),
        ("setup", "/docs/engine/0-3/guides/install"),
        ("home", "/docs/engine/0-3"),
    ] {
        assert!(
            matches!(at(w, Some("0-3"), path, false), Decision::Moved(ref t) if t == to),
            "{path}"
        );
    }
    let Decision::Asset(file) = at(w, Some("0-3"), "_assets/ab12.png", false) else {
        panic!("an asset");
    };
    assert_eq!(std::fs::read(file).expect("read"), b"png");
    for path in [
        "nope",
        "guides",
        "../manifest.json",
        "_assets/nope.png",
        "_assets/../manifest.json",
        "_root",
    ] {
        assert!(
            matches!(at(w, Some("0-3"), path, false), Decision::Missing),
            "{path}"
        );
    }
    // The dotted version is the slug's other spelling.
    assert!(
        matches!(at(w, Some("0.3"), "guides/install", false), Decision::Moved(to) if to == "/docs/engine/0-3/guides/install")
    );
    assert!(
        matches!(at(w, Some("0.3"), "", false), Decision::Moved(to) if to == "/docs/engine/0-3")
    );
    // A version without a channel is still the site's.
    assert!(matches!(at(w, Some("0-9"), "", false), Decision::HandOff));
    assert!(matches!(at(w, Some("0.9"), "", false), Decision::HandOff));
}

#[test]
fn an_active_channel_serves_its_bundle() {
    let w = world(|id| vec![row("0-3", true, Some(id), false)]);
    serves_everywhere(&w);
}

#[test]
fn a_frozen_active_channel_still_serves() {
    let w = world(|id| vec![row("0-3", true, Some(id), true)]);
    serves_everywhere(&w);
}

#[test]
fn an_active_channel_not_unpacked_here_is_cold() {
    let cold = "c".repeat(64);
    let w = world(|_| vec![row("0-3", true, Some(&cold), false)]);
    // The product root still goes to the latest version; that address is cold until it unpacks.
    assert!(matches!(at(&w, None, "", false), Decision::Found(to) if to == "/docs/engine/0-3"));
    for (path, trailing) in [
        ("", false),
        ("", true),
        ("guides/install", false),
        ("_assets/ab12.png", false),
    ] {
        assert!(
            matches!(at(&w, Some("0-3"), path, trailing), Decision::Cold(ref id) if *id == cold),
            "{path:?}"
        );
    }
    assert_ne!(w.id, cold);
}

#[test]
fn the_product_root_goes_to_the_latest_active_channel_only() {
    // 0-4 is latest but not active yet: the product root is the site's until it is.
    let w = world(|id| {
        vec![
            row("0-3", false, Some(id), false),
            row("0-4", true, None, false),
        ]
    });
    assert!(matches!(at(&w, None, "", false), Decision::HandOff));
    assert!(matches!(
        at(&w, Some("0-3"), "", false),
        Decision::Page { .. }
    ));
}

#[test]
fn a_page_gets_its_chrome_from_the_bundle_and_the_channels() {
    let w = world(|id| vec![row("0-3", true, Some(id), false)]);
    let Decision::Page {
        slug,
        bundle_id,
        path,
        page,
    } = at(&w, Some("0-3"), "guides/install", false)
    else {
        panic!("a page");
    };
    let (chrome, body) =
        chrome_of(&w.cache, &w.map, "engine", &slug, &bundle_id, &path, &page).expect("chrome");
    assert_eq!(body, "<p>install</p>");
    assert_eq!(chrome.title, "Install <it>");
    assert!(chrome
        .breadcrumbs
        .contains("<h1 class=\"docs-title\">Install &lt;it&gt;</h1>"));
    assert!(chrome.banner.is_empty() && chrome.switcher.is_empty());
    assert!(
        chrome_of(&w.cache, &w.map, "engine", "9-9", &bundle_id, &path, &page).is_err(),
        "a channel the map does not hold"
    );
}

#[test]
fn assets_have_their_type() {
    assert_eq!(content_type("PNG"), "image/png");
    assert_eq!(content_type("svg"), "image/svg+xml");
    assert_eq!(content_type("html"), "application/octet-stream");
}

/// Docs bundles over `dir` whose database never answers (a closed port).
fn offline(dir: &std::path::Path) -> DocsBundles {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(100))
        .connect_lazy("postgres://vyasa:vyasa@127.0.0.1:1/none")
        .expect("lazy pool");
    DocsBundles::new(dir.to_path_buf(), DocsBundlesRepo::new(pool))
}

#[tokio::test]
async fn a_request_serves_from_the_held_map_while_the_database_is_down() {
    let dir = tempfile::tempdir().expect("tempdir");
    let id = unpacked(dir.path(), "0-3", FILES);
    let docs = offline(dir.path());
    assert!(
        docs.map_for_request().await.is_none(),
        "no map was ever read: hand off"
    );
    docs.channels.install(ChannelMap::from_rows(
        7,
        vec![row("0-3", true, Some(&id), false)],
    ));
    let started = std::time::Instant::now();
    let map = docs.map_for_request().await.expect("the held map");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    assert_eq!(map.version, Some(7));
    assert!(matches!(
        decide(
            &map,
            &docs.cache,
            Address {
                product: "engine",
                slug: Some("0-3"),
                path: "guides/install",
                trailing: false
            }
        )
        .expect("decides"),
        Decision::Page { .. }
    ));
}

#[tokio::test]
async fn a_map_change_forgets_the_bundles_no_channel_holds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let corpus = [("", "Engine 0.3"), ("guides/install", "Install")]
        .iter()
        .map(|(p, t)| {
            json!({"id": p, "url": format!("/docs/engine/0-3/{p}"), "title": t, "headings": [], "body": t})
                .to_string()
                + "\n"
        })
        .collect::<String>();
    let mut files = FILES.to_vec();
    files.push(("search/docs.jsonl", corpus.as_str()));
    let old = unpacked(dir.path(), "0-3", &files);
    files.push(("pages/more.html", "<p>more</p>"));
    files.push(("pages/more.json", r#"{"title":"More"}"#));
    files.retain(|(p, _)| *p != "search/docs.jsonl");
    let new = unpacked(dir.path(), "0-3", &files);
    let docs = offline(dir.path());
    docs.search.ensure(&docs.cache, &old).expect("index built");
    assert!(docs.search.is_open(&old));

    let mut kept = row("0-3", true, Some(&new), false);
    kept.previous_bundle = Some(old.clone());
    docs.forget_unheld(&ChannelMap::from_rows(2, vec![kept]));
    assert!(docs.search.is_open(&old), "the last-good bundle stays");

    docs.forget_unheld(&ChannelMap::from_rows(
        3,
        vec![row("0-3", true, Some(&new), false)],
    ));
    assert!(
        !docs.search.is_open(&old),
        "a bundle no channel holds is closed"
    );
}
