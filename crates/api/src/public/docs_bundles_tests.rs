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
    // Marked durable, as the background sync leaves an unpack.
    std::fs::write(dir.join(format!("{id}.unpacked")), b"").expect("marker");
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
    let RequestMap { map, held } = docs.map_for_request().await.expect("the held map");
    assert!(held);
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
    // A build that ends after the map change (one started before it) does not open it again.
    docs.search.ensure(&docs.cache, &old).expect("built");
    assert!(!docs.search.is_open(&old), "not held: not put back");
}

#[cfg(unix)]
#[tokio::test]
async fn a_search_build_the_disk_refuses_is_retried_and_a_missing_corpus_is_remembered() {
    use std::os::unix::fs::PermissionsExt as _;

    use crate::public::docs_search::IndexState;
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
    let id = unpacked(dir.path(), "0-3", &files);
    files.retain(|(p, _)| *p != "search/docs.jsonl");
    files.push(("pages/extra.html", "<p>x</p>"));
    files.push(("pages/extra.json", r#"{"title":"X"}"#));
    let bare = unpacked(dir.path(), "0-3", &files);
    let docs = offline(dir.path());

    let search = dir.path().join(&id).join("search");
    std::fs::set_permissions(&search, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::metadata(search.join("docs.jsonl")).is_ok() {
        // Running as root: permissions do not apply, nothing to check.
        std::fs::set_permissions(&search, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        return;
    }
    assert!(docs.search.ensure(&docs.cache, &id).is_err());
    assert_eq!(
        docs.search.state(&id),
        IndexState::Missing,
        "a disk fault is not remembered as a failed bundle"
    );
    std::fs::set_permissions(&search, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    docs.search
        .ensure(&docs.cache, &id)
        .expect("built once the disk recovers");
    assert_eq!(docs.search.state(&id), IndexState::Ready);

    assert!(docs.search.ensure(&docs.cache, &bare).is_err());
    assert_eq!(
        docs.search.state(&bare),
        IndexState::Failed,
        "a bundle without a corpus is remembered as failed"
    );
}

#[tokio::test]
async fn a_database_that_never_answers_gives_the_held_map_after_the_timeout_then_none_is_read() {
    // Accepts connections and never answers, so a read waits for the pool's (long) acquire timeout.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_secs(30))
        .connect_lazy(&format!("postgres://vyasa:vyasa@127.0.0.1:{port}/none"))
        .expect("lazy pool");
    let dir = tempfile::tempdir().expect("tempdir");
    let docs = DocsBundles::new(dir.path().to_path_buf(), DocsBundlesRepo::new(pool));
    docs.channels.install(ChannelMap::from_rows(7, vec![]));
    let started = std::time::Instant::now();
    let first = docs.map_for_request().await.expect("the held map");
    let waited = started.elapsed();
    assert!(first.held);
    assert!(waited >= CHANNEL_READ_TIMEOUT, "{waited:?}");
    assert!(waited < std::time::Duration::from_secs(2), "{waited:?}");
    // Within the pause after a failed read the held map is served at once.
    let started = std::time::Instant::now();
    assert!(docs.map_for_request().await.expect("held").held);
    assert!(
        started.elapsed() < CHANNEL_READ_TIMEOUT,
        "{:?}",
        started.elapsed()
    );
    drop(listener);
}

#[test]
fn a_page_drawn_while_a_channel_is_cold_has_its_own_cache_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let here = unpacked(dir.path(), "0-3", FILES);
    let cold = "c".repeat(64);
    let cache = Cache::new(dir.path());
    let map = ChannelMap::from_rows(
        4,
        vec![
            row("0-4", true, Some(&cold), false),
            row("0-3", false, Some(&here), false),
        ],
    );
    let at = Served {
        product: "engine".into(),
        slug: "0-3".into(),
        bundle_id: here.clone(),
        path: "guides/install".into(),
        preview: false,
    };
    let before = page_key("7", &map, &cache, &at);
    // The same while nothing changes: the second request is a render cache hit.
    assert_eq!(page_key("7", &map, &cache, &at), before);
    // The cold bundle arrives: a new key, so the next request draws the switcher link to it.
    let arrived = unpacked(dir.path(), "0-4", FILES);
    let map = ChannelMap::from_rows(
        4,
        vec![
            row("0-4", true, Some(&arrived), false),
            row("0-3", false, Some(&here), false),
        ],
    );
    let after = page_key("7", &map, &cache, &at);
    assert_ne!(after, before);
    let digits = |k: &str| k.rsplit_once(":u").expect("unpacked digits").1.to_owned();
    let mut was = digits(&before).into_bytes();
    was.sort_unstable();
    assert_eq!(
        (was.as_slice(), digits(&after).as_str()),
        (b"01".as_slice(), "11"),
        "{before} {after}"
    );
}

/// Packs `engine/0-3` with `body` as its root page and a search corpus, unpacks it into `docs`' cache and stores
/// its archive; returns its id.
async fn stored(
    docs: &DocsBundles,
    storage: &dyn vyasa_core::media::StorageBackend,
    body: &str,
) -> String {
    let corpus =
        json!({"id": "", "url": "/docs/engine/0-3", "title": body, "headings": [], "body": body})
            .to_string()
            + "\n";
    let html = format!("<p>{body}</p>");
    let (id, bytes) = vyasa_core::docs_bundles::test_bundle::bundle(
        "0-3",
        &[
            ("pages/_root.html", html.as_str()),
            ("pages/_root.json", r#"{"title":"Root"}"#),
            ("search/docs.jsonl", corpus.as_str()),
        ],
    );
    vyasa_core::docs_bundles::unpack::unpack(bytes.as_slice(), docs.cache.dir(), Some(&id))
        .expect("unpacks");
    storage
        .put(&vyasa_core::docs_bundles::warm::storage_path(&id), &bytes)
        .await
        .expect("put");
    id
}

#[tokio::test]
async fn a_reload_after_a_map_change_drops_the_indexes_no_channel_holds() {
    let db = vyasa_testkit::TestDb::new().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let media = tempfile::tempdir().expect("tempdir");
    let storage = vyasa_core::media::LocalFsBackend::new(media.path());
    let docs = DocsBundles::new(
        dir.path().to_path_buf(),
        DocsBundlesRepo::new(db.pool().clone()),
    );
    let (a, b, c) = (
        stored(&docs, &storage, "a").await,
        stored(&docs, &storage, "b").await,
        stored(&docs, &storage, "c").await,
    );
    let activate = |id: String| {
        let (docs, storage) = (&docs, &storage);
        async move {
            vyasa_core::docs_bundles::activate_unpacked(
                &docs.repo,
                &docs.cache,
                storage,
                &vyasa_core::docs_bundles::ActivateRequest {
                    product: "engine",
                    slug: "0-3",
                    bundle_id: &id,
                    label: None,
                    position: None,
                    latest: true,
                },
                vyasa_db::repo::ActivationGate::Force,
                &vyasa_themes::sanitize_docs_html,
            )
            .await
            .expect("activates");
        }
    };
    // Each index built while a channel holds its bundle.
    for id in [&a, &b] {
        activate(id.clone()).await;
        // Not through a request: that gives up after CHANNEL_READ_TIMEOUT, which a busy machine can take.
        docs.reload().await.expect("map");
        docs.cache.index(id).expect("page index");
        docs.search.ensure(&docs.cache, id).expect("search index");
        assert!(docs.search.is_open(id));
    }
    activate(c.clone()).await;
    // A request reads the new map; one that got no answer in time serves the held map and a later one reads again.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let map = loop {
        let RequestMap { map, held } = docs.map_for_request().await.expect("map");
        if !held {
            break map;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no request read the new map"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };
    assert_eq!(
        map.channels("engine")[0].active_bundle.as_deref(),
        Some(c.as_str())
    );
    assert!(
        !docs.search.is_open(&a),
        "a bundle no channel holds is closed"
    );
    assert!(!docs.cache.holds_index(&a), "and its page index dropped");
    assert!(docs.search.is_open(&b), "the last-good bundle stays");
    assert!(docs.cache.holds_index(&b));
}
