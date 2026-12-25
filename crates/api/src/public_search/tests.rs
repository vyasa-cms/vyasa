#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use axum::extract::{Query, State};
use serde_json::json;
use vyasa_common::{AiConfig, DbConfig, JobsConfig, LogConfig, Secret, VyasaConfig};
use vyasa_core::docs_bundles::test_bundle::bundle;
use vyasa_db::content_models::{PostStatus, PostType};
use vyasa_db::models::Role;
use vyasa_db::repo::{NewPost, NewUser, PostsRepo, UsersRepo};
use vyasa_testkit::TestDb;

use super::{read, search, DocsVersions, Missing, PageRef, Results};

use crate::middleware::auth::CurrentUser;
use crate::middleware::principal::MaybePrincipal;
use crate::middleware::Principal;
use crate::public::docs_bundles::DocsBundles;
use crate::state::AppState;

/// Every active version.
const ALL: DocsVersions<'static> = DocsVersions::DefaultAnd(&|_| true);

const EDITOR: i64 = 95_001;

/// A site with its own database, search index and docs cache.
pub(crate) struct Site {
    pub(crate) state: AppState,
    db: TestDb,
    dir: tempfile::TempDir,
}

fn config(dir: &std::path::Path) -> VyasaConfig {
    VyasaConfig {
        secret_key: None,
        database_url: Secret::new("postgres://dummy".to_string()),
        bind_addr: "127.0.0.1:0".to_string(),
        media_dir: dir.join("media"),
        index_dir: dir.join("index"),
        registry_dir: dir.join("registry"),
        run_dir: dir.join("run"),
        debug: true,
        package_trusted_keys: Vec::new(),
        plugin_quotas: Vec::new(),
        marketplace: vyasa_common::config::SourceConfig::default(),
        updates: vyasa_common::config::SourceConfig::default(),
        db: DbConfig {
            max_connections: 4,
            acquire_timeout_secs: 5,
            statement_timeout_secs: 30,
        },
        log: LogConfig::default(),
        jobs: JobsConfig::default(),
        ai: AiConfig::default(),
        smtp: None,
        cdn: None,
        storage: None,
        trusted_proxies: Vec::new(),
        trust_cf_connecting_ip: false,
        csp_cloudflare_web_analytics: false,
        social_card_cache_bytes: vyasa_common::config::DEFAULT_SOCIAL_CARD_CACHE_BYTES,
        docs_bundles: Some(dir.join("docs")),
        docs_release_prefixes: Vec::new(),
        cms_assistant: false,
        cms_freshness: false,
        cms_import_cleanup: false,
        demo: vyasa_common::config::DemoConfig::default(),
    }
}

pub(crate) async fn site() -> Site {
    let db = TestDb::new().await;
    let dir = tempfile::tempdir().expect("tempdir");
    for sub in ["media", "index", "registry", "run", "docs"] {
        std::fs::create_dir_all(dir.path().join(sub)).expect("folder");
    }
    let state = AppState::new(config(dir.path()), db.pool().clone());
    assert!(state.search_index.is_some(), "the index opens");
    UsersRepo::new(db.pool().clone())
        .insert(&NewUser {
            id: EDITOR,
            email: "editor-ps@example.com",
            username: "editorps",
            display_name: "Editor",
            password_hash: None,
            role: Role::Editor,
            bio: "",
        })
        .await
        .expect("editor");
    Site { state, db, dir }
}

pub(crate) fn entry(id: i64, words: &str) -> NewPost {
    NewPost {
        id,
        post_type: PostType::Post,
        status: PostStatus::Published,
        slug: format!("entry-{id}"),
        title: format!("Entry {id}"),
        content: json!({"schema_version": 1, "blocks": [
            {"kind": "paragraph", "attrs": {"text": format!("Shared {words}.")}},
            {"kind": "paragraph", "attrs": {"text": "The second paragraph."}},
        ]}),
        excerpt: None,
        author_id: EDITOR,
        parent_id: None,
        meta: json!({}),
        published_at: Some(chrono::Utc::now()),
        scheduled_for: None,
        password_hash: None,
        layout: None,
        position: 0,
        path_prefix: None,
    }
}

impl Site {
    /// Stores `post` and puts `words` in the index for it, whatever its state: an index that is behind, or wrong,
    /// proposes what the rule has to refuse.
    pub(crate) async fn add(&self, post: NewPost, words: &str) {
        self.index(&post, words);
        PostsRepo::new(self.db.pool().clone())
            .insert(&post)
            .await
            .expect("entry stored");
    }

    fn index(&self, post: &NewPost, words: &str) {
        let index = self.state.search_index.as_ref().expect("index");
        index
            .upsert(&vyasa_search::index::SearchDoc {
                id: u64::try_from(post.id).unwrap(),
                post_type: post.post_type.as_str().to_owned(),
                slug: post.slug.clone(),
                title: post.title.clone(),
                body: format!("shared {words}"),
                terms: Vec::new(),
            })
            .expect("indexed");
    }

    async fn sql(&self, sql: &'static str) {
        sqlx::query(sql)
            .execute(self.db.pool())
            .await
            .expect("test SQL");
    }

    async fn find(&self, query: &str) -> Results {
        search(&self.state, query, DocsVersions::Default, 10)
            .await
            .expect("search")
    }

    fn docs(&self) -> &Arc<DocsBundles> {
        self.state.docs_bundles.as_ref().expect("docs bundles")
    }

    /// Stores a version of the engine docs whose front page says `word`; `latest` is `None` for one that is stored
    /// but not activated. Returns its bundle id.
    pub(crate) async fn docs_version(
        &self,
        slug: &str,
        word: &str,
        latest: Option<bool>,
    ) -> String {
        use vyasa_core::media::StorageBackend as _;
        let docs = self.docs();
        let url = format!("/docs/engine/{slug}");
        let line = |id: &str, url: &str, title: &str| {
            json!({"id": id, "url": url, "title": title, "headings": [], "body": word}).to_string()
        };
        // As many lines as pages, or the corpus is refused; the second names a page the bundle does not have, the
        // third one that asks not to be found.
        let corpus = format!(
            "{}\n{}\n{}\n",
            line("", &url, "Engine"),
            line("gone", &format!("{url}/gone"), "Gone"),
            line("unlisted", &format!("{url}/unlisted"), "Unlisted")
        );
        let html = format!("<h2>Start</h2><p>Say <b>{word}</b> now.</p>");
        let (id, bytes) = bundle(
            slug,
            &[
                ("pages/_root.html", html.as_str()),
                ("pages/_root.json", r#"{"title":"Engine"}"#),
                ("pages/guide.html", "<p>A page without a line.</p>"),
                ("pages/guide.json", r#"{"title":"Guide"}"#),
                ("pages/unlisted.html", "<p>Open by its address.</p>"),
                (
                    "pages/unlisted.json",
                    r#"{"title":"Unlisted","noindex":true}"#,
                ),
                ("search/docs.jsonl", corpus.as_str()),
            ],
        );
        vyasa_core::docs_bundles::unpack::unpack(bytes.as_slice(), docs.cache.dir(), Some(&id))
            .expect("unpacks");
        let storage = vyasa_core::media::LocalFsBackend::new(self.dir.path().join("media"));
        storage
            .put(&vyasa_core::docs_bundles::warm::storage_path(&id), &bytes)
            .await
            .expect("archive stored");
        if let Some(latest) = latest {
            vyasa_core::docs_bundles::activate_unpacked(
                &docs.repo,
                &docs.cache,
                &storage,
                &vyasa_core::docs_bundles::ActivateRequest {
                    product: "engine",
                    slug,
                    bundle_id: &id,
                    label: None,
                    position: None,
                    latest,
                },
                vyasa_db::repo::ActivationGate::Force,
                &vyasa_themes::sanitize_docs_html,
            )
            .await
            .expect("activated");
        }
        id
    }

    pub(crate) fn build(&self, bundle_id: &str) {
        let docs = self.docs();
        docs.search
            .ensure(&docs.cache, bundle_id)
            .expect("docs index built");
    }
}

fn ids(found: &Results) -> Vec<i64> {
    found
        .pages
        .iter()
        .filter_map(|p| match p.page {
            PageRef::Entry(id) => Some(id),
            PageRef::Docs { .. } => None,
        })
        .collect()
}

pub(crate) fn docs_page(version: &str) -> PageRef {
    PageRef::Docs {
        product: "engine".to_owned(),
        version: version.to_owned(),
        path: String::new(),
    }
}

/// One entry of every kind a visitor cannot open, each with a word of its own, all of them in the index.
async fn hidden_entries(site: &Site) -> Vec<(i64, &'static str)> {
    site.sql(
        "INSERT INTO content_types (slug, singular, plural, public) VALUES ('ps-held', 'Held', 'Held', FALSE)",
    )
    .await;
    let held = PostType::from_db("ps-held").expect("type name");
    let later = chrono::Utc::now() + chrono::Duration::days(2);
    let mut all: Vec<(NewPost, &'static str)> = Vec::new();
    for (id, word, status) in [
        (101, "draftword", PostStatus::Draft),
        (102, "scheduledword", PostStatus::Scheduled),
        (103, "privateword", PostStatus::Private),
        (104, "trashedword", PostStatus::Trash),
    ] {
        let mut post = entry(id, word);
        post.status = status;
        if status == PostStatus::Scheduled {
            post.scheduled_for = Some(later);
        }
        all.push((post, word));
    }
    let mut locked = entry(105, "lockedword");
    locked.password_hash = Some("a hash".to_owned());
    all.push((locked, "lockedword"));
    let mut typed = entry(106, "heldword");
    typed.post_type = held;
    all.push((typed, "heldword"));
    let mut block = entry(107, "blockword");
    block.post_type = PostType::Block;
    all.push((block, "blockword"));
    let mut out = Vec::new();
    for (post, word) in all {
        let id = post.id;
        site.add(post, word).await;
        out.push((id, word));
    }
    out
}

#[tokio::test]
async fn only_pages_anyone_can_open_are_found() {
    let site = site().await;
    site.add(entry(100, "openword"), "openword").await;
    let mut unlisted = entry(108, "unlistedword");
    unlisted.meta = json!({"seo_noindex": true});
    site.add(unlisted, "unlistedword").await;
    let hidden = hidden_entries(&site).await;

    let found = site.find("openword").await;
    assert_eq!(ids(&found), [100]);
    assert_eq!(found.missing, []);
    assert_eq!(found.pages[0].title, "Entry 100");
    assert!(found.pages[0].url.ends_with("entry-100"), "{found:?}");
    for (id, word) in &hidden {
        // The index does propose it: the rule is what keeps it out.
        let index = site.state.search_index.as_ref().unwrap();
        let proposed =
            super::candidates(index, word, &vyasa_search::Scope::default(), 10).expect("index");
        assert_eq!(proposed.len(), 1, "{word} is indexed");
        assert_eq!(site.find(word).await.pages, [], "{id} {word}");
    }
    assert_eq!(site.find("unlistedword").await.pages, []);
    assert_eq!(ids(&site.find("shared").await), [100]);
}

#[tokio::test]
async fn a_hidden_page_cannot_be_read_by_its_address() {
    let site = site().await;
    site.add(entry(100, "openword"), "openword").await;
    let open = read(&site.state, &PageRef::Entry(100))
        .await
        .expect("read")
        .expect("anyone can open it");
    assert_eq!(open.title, "Entry 100");
    assert_eq!(open.text, "Shared openword.\n\nThe second paragraph.");
    for (id, word) in hidden_entries(&site).await {
        let got = read(&site.state, &PageRef::Entry(id)).await.expect("read");
        assert_eq!(got, None, "{id} {word}");
    }
    let absent = read(&site.state, &PageRef::Entry(999)).await.expect("read");
    assert_eq!(absent, None);
}

#[tokio::test]
async fn a_page_unpublished_after_indexing_is_neither_found_nor_read() {
    let site = site().await;
    site.add(entry(100, "openword"), "openword").await;
    assert_eq!(ids(&site.find("openword").await), [100]);
    site.sql("UPDATE posts SET status = 'draft' WHERE id = 100")
        .await;
    assert_eq!(site.find("openword").await.pages, []);
    let got = read(&site.state, &PageRef::Entry(100)).await.expect("read");
    assert_eq!(got, None);
}

#[tokio::test]
async fn words_removed_from_a_page_are_not_returned() {
    let site = site().await;
    // The index still holds the words of an earlier text and title.
    let now = entry(100, "keptword");
    let mut before = entry(100, "removedword");
    before.title = "Removedtitle".to_owned();
    site.add(now, "keptword").await;
    site.index(&before, "removedword");
    let found = site.find("removedword").await;
    assert_eq!(ids(&found), [100], "the index is behind");
    let page = read(&site.state, &found.pages[0].page)
        .await
        .expect("read")
        .expect("open");
    let all = format!("{found:?}{page:?}").to_lowercase();
    assert!(!all.contains("removed"), "{all}");
    assert!(page.text.contains("keptword"));
}

#[tokio::test]
async fn a_timed_block_outside_its_window_is_not_read() {
    let site = site().await;
    let mut post = entry(100, "openword");
    let timed = |until: &str, text: &str| {
        json!({"kind": "timed", "attrs": {"until": until}, "children": [
            {"kind": "paragraph", "attrs": {"text": text}}
        ]})
    };
    let blocks = post.content["blocks"].as_array_mut().expect("blocks");
    blocks.push(timed("2001-01-01T00:00:00Z", "Closedword."));
    blocks.push(timed("2999-01-01T00:00:00Z", "Stillopen."));
    site.add(post, "openword").await;
    let page = read(&site.state, &PageRef::Entry(100))
        .await
        .expect("read")
        .expect("open");
    assert_eq!(
        page.text,
        "Shared openword.\n\nThe second paragraph.\n\nStillopen."
    );
}

#[tokio::test]
async fn docs_hits_name_their_version() {
    let site = site().await;
    site.add(entry(100, "sameword"), "sameword").await;
    let old = site.docs_version("0-2", "sameword", Some(false)).await;
    let new = site.docs_version("0-3", "sameword", Some(true)).await;
    site.build(&old);
    site.build(&new);

    let found = site.find("sameword").await;
    assert_eq!(found.missing, []);
    let pages: Vec<_> = found.pages.iter().map(|p| p.page.clone()).collect();
    // The page of the corpus that the bundle does not have is not offered.
    assert_eq!(pages, [PageRef::Entry(100), docs_page("0-3")]);
    assert_eq!(found.pages[1].url, "/docs/engine/0-3");
    assert_eq!(found.pages[1].title, "Engine");

    let every = search(&site.state, "sameword", ALL, 10)
        .await
        .expect("search");
    let pages: Vec<_> = every.pages.iter().map(|p| p.page.clone()).collect();
    assert_eq!(
        pages,
        [PageRef::Entry(100), docs_page("0-3"), docs_page("0-2")],
        "the default version comes before the others"
    );
    let two = search(&site.state, "sameword", ALL, 2)
        .await
        .expect("search");
    assert_eq!(two.pages, every.pages[..2]);

    let page = read(&site.state, &docs_page("0-2"))
        .await
        .expect("read")
        .expect("an active version");
    assert_eq!(page.title, "Engine");
    assert_eq!(page.url, "/docs/engine/0-2");
    assert_eq!(page.text, "Start\n\nSay sameword now.");
}

#[tokio::test]
async fn an_inactive_docs_bundle_is_not_searched() {
    let site = site().await;
    let active = site.docs_version("0-3", "activeword", Some(true)).await;
    let stored = site.docs_version("0-4", "storedword", None).await;
    site.build(&active);
    site.build(&stored);
    let found = search(&site.state, "storedword", ALL, 10)
        .await
        .expect("search");
    assert_eq!(found, Results::default());
    let got = read(&site.state, &docs_page("0-4")).await.expect("read");
    assert_eq!(got, None);
    assert_eq!(site.find("activeword").await.pages.len(), 1);
}

#[tokio::test]
async fn only_the_docs_bundle_served_now_is_searched_and_read() {
    let site = site().await;
    let first = site.docs_version("0-3", "firstword", Some(true)).await;
    let second = site.docs_version("0-3", "secondword", Some(true)).await;
    site.build(&first);
    site.build(&second);
    let served = async |word: &str, other: &str| {
        assert_eq!(site.find(word).await.pages.len(), 1, "{word}");
        assert_eq!(site.find(other).await, Results::default());
        let page = read(&site.state, &docs_page("0-3"))
            .await
            .expect("read")
            .expect("served");
        assert_eq!(page.text, format!("Start\n\nSay {word} now."));
    };
    served("secondword", "firstword").await;
    crate::docs_activate::rollback(
        site.docs(),
        &vyasa_core::media::LocalFsBackend::new(site.dir.path().join("media")),
        site.state.cdn.as_ref(),
        "engine",
        "0-3",
    )
    .await
    .expect("rolled back");
    served("firstword", "secondword").await;

    // A version that serves nothing.
    site.sql("UPDATE docs_channels SET active_bundle = NULL, latest = false")
        .await;
    let found = search(&site.state, "firstword", ALL, 10)
        .await
        .expect("search");
    assert_eq!(found, Results::default());
    let got = read(&site.state, &docs_page("0-3")).await.expect("read");
    assert_eq!(got, None);
}

#[tokio::test]
async fn a_product_without_a_default_version_is_reported() {
    let site = site().await;
    let id = site.docs_version("0-3", "sameword", Some(false)).await;
    site.build(&id);
    site.sql("UPDATE docs_channels SET latest = false").await;
    let found = site.find("sameword").await;
    assert_eq!(found.pages, []);
    let missing = Missing::Docs {
        product: "engine".to_owned(),
        version: "0-3".to_owned(),
        building: false,
    };
    assert_eq!(found.missing, [missing]);
    let all = search(&site.state, "sameword", ALL, 10)
        .await
        .expect("search");
    assert_eq!((all.pages.len(), all.missing), (1, vec![]));
}

#[tokio::test]
async fn an_unbuilt_docs_index_is_reported_and_posts_still_come() {
    let site = site().await;
    site.add(entry(100, "sameword"), "sameword").await;
    let id = site.docs_version("0-3", "sameword", Some(true)).await;

    let found = site.find("sameword").await;
    assert_eq!(ids(&found), [100]);
    assert_eq!(found.pages.len(), 1);
    assert_eq!(
        found.missing,
        [Missing::Docs {
            product: "engine".to_owned(),
            version: "0-3".to_owned(),
            building: true,
        }]
    );
    // The search started the build: the docs come without anyone asking for it.
    let docs = site.docs();
    let ready = async {
        while docs.search.get(&id).is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), ready)
        .await
        .expect("the index was built");
    let found = site.find("sameword").await;
    assert_eq!(found.missing, []);
    assert_eq!(found.pages.len(), 2);
}

#[tokio::test]
async fn a_docs_index_that_cannot_be_built_is_not_said_to_be_on_its_way() {
    let site = site().await;
    let id = site.docs_version("0-3", "sameword", Some(true)).await;
    let docs = site.docs();
    // A corpus with fewer lines than the bundle has pages is refused.
    let corpus = docs.cache.dir().join(&id).join("search/docs.jsonl");
    std::fs::write(&corpus, "").expect("corpus emptied");
    assert!(docs.search.ensure(&docs.cache, &id).is_err());

    assert_eq!(
        site.find("sameword").await.missing,
        [Missing::Docs {
            product: "engine".to_owned(),
            version: "0-3".to_owned(),
            building: false,
        }]
    );
}

#[tokio::test]
async fn an_absent_entry_index_is_reported_and_a_long_query_refused() {
    let mut site = site().await;
    site.state.search_index = None;
    let found = site.find("anything").await;
    assert_eq!(found.pages, []);
    assert_eq!(found.missing, [Missing::Entries]);
    assert_eq!(site.find("  ").await, Results::default());
    let long = "x".repeat(super::MAX_QUERY_BYTES + 1);
    assert!(search(&site.state, &long, DocsVersions::Default, 10)
        .await
        .is_err());
}

#[tokio::test]
async fn the_search_route_answers_as_before() {
    let site = site().await;
    site.add(entry(100, "openword"), "openword").await;
    hidden_entries(&site).await;
    let user = UsersRepo::new(site.db.pool().clone())
        .get(EDITOR)
        .await
        .expect("editor");
    let editor = || {
        Some(Principal::Session(CurrentUser {
            token: "t".to_owned(),
            user: user.clone(),
        }))
    };
    let ask = |principal: Option<Principal>, q: &str| {
        let params: Query<crate::rest::search::SearchParams> =
            Query::try_from_uri(&format!("/x?q={q}").parse().unwrap()).unwrap();
        crate::rest::search::search(State(site.state.clone()), MaybePrincipal(principal), params)
    };
    let hits = |body: &serde_json::Value| {
        let mut ids: Vec<_> = body["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_str().unwrap().to_owned())
            .collect();
        ids.sort();
        ids
    };
    let visitor = ask(None, "openword").await.ok().expect("answer").0;
    assert_eq!(
        visitor,
        json!({"query": "openword", "hits": [{
            "id": "100",
            "slug": "entry-100",
            "title": "Entry 100",
            "url": "/post/entry-100",
            "excerpt": null,
            "snippet": "shared <mark>openword</mark>",
        }]})
    );
    let all = ask(None, "shared").await.ok().expect("answer").0;
    assert_eq!(hits(&all), ["100"]);
    // An editor also gets the types that are not public, and no draft, private or locked entry.
    let all = ask(editor(), "shared").await.ok().expect("answer").0;
    assert_eq!(hits(&all), ["100", "106", "107"]);
    let empty = ask(None, "").await.ok().expect("answer").0;
    assert_eq!(empty, json!({"query": "", "hits": []}));
}

#[tokio::test]
async fn a_docs_page_marked_noindex_is_not_found_but_can_be_read() {
    let site = site().await;
    let id = site.docs_version("0-3", "sameword", Some(true)).await;
    site.build(&id);
    let found = site.find("sameword").await;
    assert_eq!(found.missing, []);
    let pages: Vec<_> = found.pages.iter().map(|p| p.page.clone()).collect();
    assert_eq!(pages, [docs_page("0-3")]);

    let unlisted = PageRef::Docs {
        product: "engine".to_owned(),
        version: "0-3".to_owned(),
        path: "unlisted".to_owned(),
    };
    let page = read(&site.state, &unlisted).await.expect("read");
    assert_eq!(page.expect("open").text, "Open by its address.");
}

#[tokio::test]
async fn docs_pages_that_are_not_offered_do_not_take_the_place_of_one_that_is() {
    let site = site().await;
    let id = site.docs_version("0-3", "sameword", Some(true)).await;
    site.build(&id);
    // The titles of the two that are not offered match, so they rank first.
    let found = search(
        &site.state,
        "sameword gone unlisted",
        DocsVersions::Default,
        1,
    )
    .await
    .expect("search");
    assert_eq!(found.missing, []);
    let pages: Vec<_> = found.pages.iter().map(|p| p.page.clone()).collect();
    assert_eq!(pages, [docs_page("0-3")]);
}

#[tokio::test]
async fn a_docs_version_that_is_not_on_disk_is_not_there_to_read() {
    let site = site().await;
    let id = site.docs_version("0-3", "sameword", Some(true)).await;
    assert!(read(&site.state, &docs_page("0-3"))
        .await
        .expect("read")
        .is_some());
    // As on a server that has not unpacked it: no folder, and nothing remembered of one.
    let cache = &site.docs().cache;
    std::fs::remove_dir_all(cache.dir().join(&id)).expect("removed");
    cache.recheck(&id);
    assert!(!cache.is_unpacked(&id), "the bundle is gone");
    assert_eq!(
        read(&site.state, &docs_page("0-3")).await.expect("read"),
        None
    );
}

#[tokio::test]
async fn an_entry_index_that_is_still_empty_is_reported() {
    let site = site().await;
    assert_eq!(site.find("openword").await.missing, []);

    // An entry that search leaves out does not make the index look unfilled.
    let posts = PostsRepo::new(site.db.pool().clone());
    let mut unlisted = entry(100, "openword");
    unlisted.meta = json!({"seo_noindex": true});
    posts.insert(&unlisted).await.expect("entry stored");
    assert_eq!(site.find("openword").await.missing, []);

    let listed = entry(101, "openword");
    posts.insert(&listed).await.expect("entry stored");
    let found = site.find("openword").await;
    assert_eq!(found.pages, []);
    assert_eq!(found.missing, [Missing::Entries]);

    site.index(&listed, "openword");
    let found = site.find("openword").await;
    assert_eq!(ids(&found), [101]);
    assert_eq!(found.missing, []);
}

#[tokio::test]
async fn an_empty_entry_index_is_reported_when_the_entries_cannot_be_counted() {
    let site = site().await;
    assert_eq!(site.find("openword").await.missing, []);
    site.sql("ALTER TABLE posts RENAME TO posts_away").await;
    let found = site.find("openword").await;
    assert_eq!(found.pages, []);
    assert_eq!(found.missing, [Missing::Entries]);
}
