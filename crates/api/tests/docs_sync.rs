//! Docs syncs through the server: which links a changed docs version broke,
//! what is left alone, and that nothing on the site changes.
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::{login_cookie, seed_user};
use serde_json::{json, Value};
use vyasa_core::docs_bundles::test_bundle;
use vyasa_core::docs_bundles::unpack::unpack;
use vyasa_core::docs_bundles::warm::storage_path;
use vyasa_core::docs_bundles::{activate_unpacked, ActivateRequest, Cache};
use vyasa_core::media::{LocalFsBackend, StorageBackend};
use vyasa_db::models::Role;
use vyasa_db::repo::{DocsBundlesRepo, PluginsRepo};
use vyasa_testkit::{TestDb, TestServer};

const SYNCS: &str = "/api/v1/docs-syncs";
const DOCS_WASM: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../plugins/docs/docs-component.wasm"
);

struct Site {
    db: TestDb,
    server: TestServer,
    admin: String,
    cache: tempfile::TempDir,
    media: tempfile::TempDir,
}

/// The server, with docs bundles on, reading the two folders.
fn server(
    db: &TestDb,
    assistant: bool,
    cache: &tempfile::TempDir,
    media: &tempfile::TempDir,
) -> TestServer {
    TestServer::builder(common::BIN, db)
        .env("VYASA_SECRET_KEY", "test-secret-for-sealing-keys")
        .env(
            "VYASA_CMS_ASSISTANT",
            if assistant { "true" } else { "false" },
        )
        .env("VYASA_DOCS_BUNDLES", "true")
        .env("VYASA_DOCS_CACHE_DIR", cache.path().display().to_string())
        .env("VYASA_MEDIA_DIR", media.path().display().to_string())
        .start()
}

impl Site {
    async fn start(assistant: bool) -> Self {
        Self::start_on(TestDb::new().await, assistant).await
    }

    async fn start_on(db: TestDb, assistant: bool) -> Self {
        let user = seed_user(db.pool(), Role::Admin).await;
        let cache = tempfile::tempdir().unwrap();
        let media = tempfile::tempdir().unwrap();
        let server = server(&db, assistant, &cache, &media);
        let admin = login_cookie(server.base(), &user.email, &user.password);
        Self {
            db,
            server,
            admin,
            cache,
            media,
        }
    }

    fn send_as(&self, cookie: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let request =
            ureq::request(method, &format!("{}{path}", self.server.base())).set("Cookie", cookie);
        let response = match body {
            Some(body) => request.send_json(body),
            None => request.call(),
        };
        let response = match response {
            Ok(response) | Err(ureq::Error::Status(_, response)) => response,
            Err(err) => panic!("{method} {path}: {err}"),
        };
        let status = response.status();
        (status, response.into_json().unwrap_or(Value::Null))
    }

    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.send_as(&self.admin, method, path, body);
        assert!(status < 300, "{method} {path}: {status} {value}");
        value
    }

    async fn sql(&self, statement: &str) {
        sqlx::query(sqlx::AssertSqlSafe(statement.to_owned()))
            .execute(self.db.pool())
            .await
            .unwrap();
    }

    /// Makes `channel` of the product `engine` serve a bundle of `pages`
    /// (path, title, words) that redirects `redirects`.
    async fn activate(
        &self,
        channel: &str,
        latest: bool,
        pages: &[(&str, &str, &str)],
        redirects: &[(&str, &str)],
    ) {
        let mut files = Vec::new();
        for (path, title, words) in pages {
            let path = if path.is_empty() { "_root" } else { path };
            files.push((format!("pages/{path}.html"), format!("<p>{words}</p>")));
            files.push((
                format!("pages/{path}.json"),
                json!({ "title": title }).to_string(),
            ));
        }
        if !redirects.is_empty() {
            let map: serde_json::Map<String, Value> = redirects
                .iter()
                .map(|(from, to)| ((*from).to_owned(), json!(to)))
                .collect();
            files.push(("redirects.json".to_owned(), Value::Object(map).to_string()));
        }
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_str()))
            .collect();
        let (id, bytes) = test_bundle::bundle(channel, &files);
        unpack(bytes.as_slice(), self.cache.path(), Some(&id)).expect("unpacks");
        let storage = LocalFsBackend::new(self.media.path());
        storage.put(&storage_path(&id), &bytes).await.expect("put");
        activate_unpacked(
            &DocsBundlesRepo::new(self.db.pool().clone()),
            &Arc::new(Cache::new(self.cache.path())),
            &storage,
            &ActivateRequest {
                product: "engine",
                slug: channel,
                bundle_id: &id,
                label: Some(channel),
                position: Some(0),
                latest,
            },
            vyasa_db::repo::ActivationGate::Force,
            &vyasa_themes::sanitize_docs_html,
        )
        .await
        .expect("activates");
    }

    /// A published post with one paragraph of links, one per address.
    async fn page(&self, title: &str, links: &[&str]) -> i64 {
        let text = links
            .iter()
            .map(|href| ["<a href=\"", href, "\">see</a>"].concat())
            .collect::<Vec<_>>()
            .join(" ");
        let made = self.ok(
            "POST",
            "/api/v1/posts",
            Some(json!({
                "title": title,
                "content": {"schema_version": 1, "blocks": [
                    {"kind": "paragraph", "attrs": {"text": text}}
                ]},
            })),
        );
        let id = made["id"]
            .as_i64()
            .or_else(|| made["id"].as_str()?.parse().ok())
            .unwrap();
        sqlx::query("UPDATE posts SET status = 'published', published_at = now() WHERE id = $1")
            .bind(id)
            .execute(self.db.pool())
            .await
            .unwrap();
        id
    }

    async fn menu(&self, links: &[&str]) {
        self.sql("INSERT INTO menus (id, name, slug) VALUES (71, 'Docs links', 'docs-links')")
            .await;
        for (at, url) in links.iter().enumerate() {
            sqlx::query(
                "INSERT INTO menu_items (id, menu_id, label, url) VALUES ($1, 71, 'Go', $2)",
            )
            .bind(7100 + i64::try_from(at).unwrap())
            .bind(url)
            .execute(self.db.pool())
            .await
            .unwrap();
        }
    }

    /// Runs a docs sync and waits for its report.
    async fn sync(&self) -> Value {
        let started = self.ok("POST", SYNCS, None);
        let path = format!("{SYNCS}/{}", started["id"].as_str().unwrap());
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let report = self.ok("GET", &path, None);
            if report["status"] != "running" {
                assert_eq!(report["status"], "done", "{report}");
                return report;
            }
            assert!(Instant::now() < deadline, "the sync never ended: {report}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    /// The findings of a report as `(kind, href, target)`, sorted. A menu
    /// item's href starts with `menu `.
    fn found(&self, report: &Value) -> Vec<(String, String, String)> {
        let path = format!("{SYNCS}/{}/findings", report["id"].as_str().unwrap());
        let list = self.ok("GET", &path, None);
        let mut found: Vec<_> = list["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let text = |name: &str| item[name].as_str().unwrap_or_default().to_owned();
                let at = if item["menu_item_id"].is_null() {
                    ""
                } else {
                    "menu "
                };
                (
                    text("kind"),
                    format!("{at}{}", text("href")),
                    text("target"),
                )
            })
            .collect();
        found.sort();
        found
    }

    /// Everything a docs sync must leave as it was.
    async fn content(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for table in [
            "posts",
            "post_revisions",
            "menus",
            "menu_items",
            "options",
            "redirects",
            "content_proposals",
            "managed_entries",
            "docs_channels",
        ] {
            let rows: Value = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT coalesce(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text), '[]')
                 FROM {table} t"
            )))
            .fetch_one(self.db.pool())
            .await
            .unwrap();
            out.push(rows);
        }
        out
    }
}

fn finding(kind: &str, href: &str, target: &str) -> (String, String, String) {
    (kind.to_owned(), href.to_owned(), target.to_owned())
}

const ROOT: (&str, &str, &str) = ("", "Engine", "the engine");
const BEFORE: [(&str, &str, &str); 5] = [
    ROOT,
    ("guides", "Guides", "all the guides"),
    ("guides/install", "Install", "how to install"),
    ("guides/legacy", "Legacy", "the old way"),
    ("guides/moved", "Moved", "a page with a redirect"),
];
const AFTER: [(&str, &str, &str); 3] = [
    ROOT,
    ("guides", "Guides", "all the guides"),
    ("guides/setup", "Install", "how to install"),
];

const INSTALL: &str = "/docs/engine/1-0/guides/install";
const LEGACY: &str = "/docs/engine/1-0/guides/legacy";
const SETUP: &str = "/docs/engine/1-0/guides/setup";
/// Still opens, was never there, or is another site's.
const LEFT_ALONE: [&str; 5] = [
    "/docs/engine/1-0/guides",
    "/docs/engine/1-0/guides/moved",
    "/docs/engine/1-0/guides/never",
    "https://elsewhere.example/docs/engine/1-0/guides/install",
    "/about",
];

/// A site with links into `engine/1-0`, seen once by a docs sync.
async fn linked_site() -> Site {
    let site = Site::start(true).await;
    site.activate("1-0", true, &BEFORE, &[]).await;
    let mut links = vec![INSTALL, LEGACY];
    links.extend(LEFT_ALONE);
    site.page("Links", &links).await;
    site.menu(&[INSTALL, "/docs/engine/1-0/guides"]).await;
    let first = site.sync().await;
    assert_eq!(first["changes"], 0, "{first}");
    assert!(site.found(&first).is_empty());
    site
}

async fn change_docs(site: &Site) {
    site.activate("1-0", true, &AFTER, &[("guides/moved", "guides/setup")])
        .await;
}

fn expected() -> Vec<(String, String, String)> {
    vec![
        finding("gone_link", LEGACY, ""),
        finding("moved_link", INSTALL, SETUP),
        finding("moved_link", &format!("menu {INSTALL}"), SETUP),
    ]
}

#[tokio::test]
async fn a_docs_sync_changes_nothing() {
    let site = linked_site().await;
    change_docs(&site).await;
    let before = site.content().await;
    let report = site.sync().await;
    assert_eq!(site.found(&report).len(), 3, "{report}");
    assert_eq!(before, site.content().await);
}

#[tokio::test]
async fn a_replaced_bundle_reports_its_broken_links_once() {
    let site = linked_site().await;
    change_docs(&site).await;
    let report = site.sync().await;
    assert_eq!(report["changes"], 1, "{report}");
    assert_eq!(report["counts"]["moved_link"], 2, "{report}");
    assert_eq!(report["counts"]["gone_link"], 1, "{report}");
    assert_eq!(site.found(&report), expected());
    // Seen now: the next run has nothing to compare.
    let again = site.sync().await;
    assert_eq!(again["changes"], 0, "{again}");
    assert!(site.found(&again).is_empty());
}

#[tokio::test]
async fn a_removed_redirect_over_a_page_a_bundle_serves_breaks_nothing() {
    let site = linked_site().await;
    site.sql(&format!(
        "INSERT INTO redirects (from_path, to_path) VALUES ('{INSTALL}', '/about')"
    ))
    .await;
    let kept = site.sync().await;
    assert!(site.found(&kept).is_empty(), "{kept}");
    site.sql("DELETE FROM redirects").await;
    let removed = site.sync().await;
    assert_eq!(removed["changes"], 1, "{removed}");
    assert!(site.found(&removed).is_empty(), "{removed}");
}

#[tokio::test]
async fn a_first_run_compares_with_the_bundle_a_channel_served_before() {
    let site = Site::start(true).await;
    site.activate("1-0", true, &BEFORE, &[]).await;
    change_docs(&site).await;
    site.page("Links", &[INSTALL]).await;
    let report = site.sync().await;
    assert_eq!(
        site.found(&report),
        vec![finding("moved_link", INSTALL, SETUP)]
    );
}

#[tokio::test]
async fn an_added_version_breaks_nothing_and_a_retired_one_moves_to_the_latest() {
    let site = linked_site().await;
    site.activate("2-0", true, &AFTER, &[]).await;
    let added = site.sync().await;
    assert_eq!(added["changes"], 0, "{added}");
    assert!(site.found(&added).is_empty());

    site.sql("DELETE FROM docs_channels WHERE product = 'engine' AND slug = '1-0'")
        .await;
    let retired = site.sync().await;
    assert_eq!(retired["changes"], 1, "{retired}");
    let found = site.found(&retired);
    let to = "/docs/engine/2-0/guides/setup";
    assert!(
        found.contains(&finding("moved_link", INSTALL, to)),
        "{found:?}"
    );
    assert!(
        found.contains(&finding("gone_link", LEGACY, "")),
        "{found:?}"
    );
}

#[tokio::test]
async fn the_docs_plugins_pages_are_compared_too() {
    let db = TestDb::new().await;
    let wasm = std::fs::read(DOCS_WASM).unwrap();
    let plugins = PluginsRepo::new(db.pool().clone());
    let plugin = plugins
        .create(
            "vyasa-docs",
            "0.1.0",
            &wasm,
            &vyasa_plugins::host::sha256_hex(&wasm),
            &json!([
                "log:write",
                "kv:read",
                "kv:write",
                "entries:sync",
                "db:publish:posts",
                "net:fetch:api.github.com",
                "net:fetch:raw.githubusercontent.com",
                "tasks:extended",
                "assets:script"
            ]),
        )
        .await
        .unwrap();
    plugins.set_enabled(plugin.id, true).await.unwrap();
    let site = Site::start_on(db, true).await;
    site.sql(
        "INSERT INTO posts (id, author_id, type, status, slug, title, content, meta, path, published_at)
         SELECT 72, id, 'doc', 'published', 'install', 'Install',
                '{\"schema_version\":1,\"blocks\":[{\"kind\":\"paragraph\",\"attrs\":{\"text\":\"how to install\"}}]}',
                '{\"fields\":{}}', 'guides/install', now()
         FROM users LIMIT 1",
    )
    .await;
    site.page("Links", &["/docs/guides/install"]).await;
    let first = site.sync().await;
    assert_eq!(first["changes"], 0, "{first}");

    site.sql("UPDATE posts SET slug = 'setup', path = 'guides/setup' WHERE id = 72")
        .await;
    let report = site.sync().await;
    assert_eq!(
        site.found(&report),
        vec![finding(
            "moved_link",
            "/docs/guides/install",
            "/docs/guides/setup"
        )],
        "{report}"
    );

    // A password-protected page still opens. One that is gone does not, and
    // its managed entry does not hide it from the version.
    site.sql(
        "INSERT INTO managed_entries (post_id, plugin_id, ext_key) SELECT 72, id, 'install'
         FROM plugins LIMIT 1",
    )
    .await;
    site.page("More", &["/docs/guides/setup"]).await;
    site.sql("UPDATE posts SET password_hash = 'x' WHERE id = 72")
        .await;
    let locked = site.sync().await;
    assert!(site.found(&locked).is_empty(), "{locked}");

    site.sql("UPDATE posts SET status = 'draft' WHERE id = 72")
        .await;
    let drafted = site.sync().await;
    assert_eq!(
        site.found(&drafted),
        vec![finding("gone_link", "/docs/guides/setup", "")],
        "{drafted}"
    );
}

#[tokio::test]
async fn an_older_served_version_keeps_its_links() {
    let site = linked_site().await;
    site.activate("2-0", true, &AFTER, &[]).await;
    site.activate("1-0", false, &BEFORE, &[]).await;
    let report = site.sync().await;
    assert!(site.found(&report).is_empty(), "{report}");
}

#[tokio::test]
async fn a_docs_sync_needs_a_person_who_may_edit_others_posts() {
    let site = Site::start(true).await;
    let author = seed_user(site.db.pool(), Role::Author).await;
    let cookie = login_cookie(site.server.base(), &author.email, &author.password);
    for (method, path) in [
        ("POST", ""),
        ("GET", ""),
        ("GET", "/1"),
        ("GET", "/1/findings"),
        ("POST", "/1/cancel"),
    ] {
        let path = format!("{SYNCS}{path}");
        let (status, body) = site.send_as(&cookie, method, &path, None);
        assert_eq!(status, 403, "{method} {path}: {body}");
    }
}

#[tokio::test]
async fn every_route_is_404_with_the_flag_off() {
    let site = Site::start(false).await;
    for (method, path) in [
        ("POST", ""),
        ("GET", ""),
        ("GET", "/1"),
        ("GET", "/1/findings"),
        ("POST", "/1/cancel"),
    ] {
        let path = format!("{SYNCS}{path}");
        let (status, body) = site.send_as(&site.admin, method, &path, None);
        assert_eq!(status, 404, "{method} {path}: {body}");
    }
}
