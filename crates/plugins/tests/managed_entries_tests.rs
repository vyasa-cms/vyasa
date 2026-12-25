//! Managed entries: idempotent, parent-first, validated, owned, detachable.
#![allow(clippy::pedantic, clippy::unwrap_used, clippy::expect_used)]

use vyasa_plugins::broker::Broker;
use vyasa_plugins::hostdata::{self, Ctx, EntryInput};
use vyasa_testkit::TestDb;

struct Env {
    _db: TestDb,
    pool: sqlx::PgPool,
    broker: Broker,
    plugin: i64,
    other: i64,
    bare: i64,
}

async fn setup() -> Env {
    let db = TestDb::new().await;
    let pool = db.pool().clone();
    sqlx::query("INSERT INTO users (id, email, username, display_name, role, email_verified_at) VALUES ($1, 'a@example.com', 'admin', 'Admin', 'admin', now())")
        .bind(vyasa_common::next_id_i64()).execute(&pool).await.unwrap();
    vyasa_db::content_models::PostType::register_plugin_types(&["managed-doc"]).unwrap();
    vyasa_db::content_models::PostType::set_traits("managed-doc", true, None).unwrap();
    let repo = vyasa_db::repo::PluginsRepo::new(pool.clone());
    let caps = serde_json::json!(["entries:sync", "db:publish:posts"]);
    let plugin = repo
        .create("syncer", "0.1.0", b"{}", "aa", &caps)
        .await
        .unwrap()
        .id;
    let other = repo
        .create("rival", "0.1.0", b"{}", "bb", &caps)
        .await
        .unwrap()
        .id;
    let bare = repo
        .create(
            "bare",
            "0.1.0",
            b"{}",
            "cc",
            &serde_json::json!(["log:write"]),
        )
        .await
        .unwrap()
        .id;
    Env {
        broker: Broker::new(repo, pool.clone()),
        _db: db,
        pool,
        plugin,
        other,
        bare,
    }
}

fn ctx<'a>(e: &'a Env, id: i64) -> Ctx<'a> {
    Ctx {
        broker: &e.broker,
        pool: &e.pool,
        plugin_id: id,
        task: false,
    }
}

fn entry(key: &str, parent: Option<&str>, title: &str, hash: &str) -> EntryInput {
    EntryInput {
        post_type: "managed-doc".into(),
        key: key.into(),
        parent_key: parent.map(str::to_owned),
        slug: String::new(),
        title: title.into(),
        excerpt: String::new(),
        blocks_json: r#"[{"kind":"paragraph","attrs":{"text":"hello"},"children":[]}]"#.into(),
        position: 10,
        status: "published".into(),
        terms: vec![],
        fields_json: "{}".into(),
        seo_json: "{}".into(),
        source_hash: hash.into(),
        edit_url: "https://github.com/o/r/edit/main/docs/a.md".into(),
    }
}

#[tokio::test]
async fn the_first_put_creates_the_same_hash_changes_nothing_a_new_hash_updates() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let a = hostdata::put_entry(&c, entry("a.md", None, "Alpha", "h1"))
        .await
        .unwrap();
    assert_eq!(a.outcome, "created");
    let again = hostdata::put_entry(&c, entry("a.md", None, "Alpha", "h1"))
        .await
        .unwrap();
    assert_eq!((again.outcome.as_str(), again.id), ("unchanged", a.id));
    let changed = hostdata::put_entry(&c, entry("a.md", None, "Alpha v2", "h2"))
        .await
        .unwrap();
    assert_eq!((changed.outcome.as_str(), changed.id), ("updated", a.id));
    let title: String = sqlx::query_scalar("SELECT title FROM posts WHERE id = $1")
        .bind(i64::try_from(a.id).unwrap())
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(title, "Alpha v2");
}

#[tokio::test]
async fn children_need_their_parent_first_and_get_paths_and_positions() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let err = hostdata::put_entry(&c, entry("g/i.md", Some("g"), "Install", "h"))
        .await
        .unwrap_err();
    assert!(err.contains("parent"), "{err}");
    hostdata::put_entry(&c, entry("g", None, "Guides", "h"))
        .await
        .unwrap();
    let child = hostdata::put_entry(&c, entry("g/i.md", Some("g"), "Install", "h"))
        .await
        .unwrap();
    let path: Option<String> = sqlx::query_scalar("SELECT path FROM posts WHERE id = $1")
        .bind(i64::try_from(child.id).unwrap())
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(path.as_deref(), Some("guides/install"));
}

#[tokio::test]
async fn list_managed_returns_only_this_plugins_entries_with_their_hash() {
    let e = setup().await;
    hostdata::put_entry(&ctx(&e, e.plugin), entry("a.md", None, "A", "ha"))
        .await
        .unwrap();
    hostdata::put_entry(&ctx(&e, e.other), entry("a.md", None, "Rival A", "hr"))
        .await
        .unwrap();
    let mine = hostdata::list_managed(&ctx(&e, e.plugin), "managed-doc".into())
        .await
        .unwrap();
    assert_eq!(mine.len(), 1);
    assert_eq!(
        (mine[0].key.as_str(), mine[0].source_hash.as_str()),
        ("a.md", "ha")
    );
    // The same key under another plugin is another entry, with another slug.
    let slugs: Vec<String> =
        sqlx::query_scalar("SELECT slug FROM posts WHERE type = 'managed-doc' ORDER BY id")
            .fetch_all(&e.pool)
            .await
            .unwrap();
    assert_eq!(slugs.len(), 2);
}

#[tokio::test]
async fn a_plugin_without_the_capability_is_denied() {
    let e = setup().await;
    let err = hostdata::put_entry(&ctx(&e, e.bare), entry("a.md", None, "A", "h"))
        .await
        .unwrap_err();
    assert_eq!(err, "capability-denied");
    assert_eq!(
        hostdata::list_managed(&ctx(&e, e.bare), "managed-doc".into())
            .await
            .unwrap_err(),
        "capability-denied"
    );
    assert_eq!(
        hostdata::delete_entry(&ctx(&e, e.bare), "a.md".into())
            .await
            .unwrap_err(),
        "capability-denied"
    );
}

#[tokio::test]
async fn invalid_input_is_refused_before_anything_is_written() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let mut bad = entry("a.md", None, "A", "h");
    bad.blocks_json = r#"[{"kind":"heading","attrs":{"level":1,"text":"x"},"children":[]}]"#.into();
    assert!(hostdata::put_entry(&c, bad)
        .await
        .unwrap_err()
        .contains("heading"));
    let mut bad = entry("b.md", None, "B", "h");
    bad.blocks_json = "not json".into();
    assert!(hostdata::put_entry(&c, bad).await.is_err());
    let mut bad = entry("c.md", None, "C", "h");
    bad.post_type = "post".into();
    assert!(
        hostdata::put_entry(&c, bad)
            .await
            .unwrap_err()
            .contains("custom"),
        "only plugin-registered custom types"
    );
    let mut bad = entry("d.md", None, "D", "h");
    bad.status = "scheduled".into();
    assert!(hostdata::put_entry(&c, bad).await.is_err());
    let mut bad = entry("e.md", None, "", "h");
    bad.title = String::new();
    assert!(hostdata::put_entry(&c, bad).await.is_err());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM posts WHERE type = 'managed-doc'")
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn publishing_needs_the_publish_capability() {
    let e = setup().await;
    let repo = vyasa_db::repo::PluginsRepo::new(e.pool.clone());
    let drafty = repo
        .create(
            "drafty",
            "0.1.0",
            b"{}",
            "dd",
            &serde_json::json!(["entries:sync"]),
        )
        .await
        .unwrap()
        .id;
    let err = hostdata::put_entry(&ctx(&e, drafty), entry("a.md", None, "A", "h"))
        .await
        .unwrap_err();
    assert_eq!(err, "capability-denied");
    let mut draft = entry("a.md", None, "A", "h");
    draft.status = "draft".into();
    assert_eq!(
        hostdata::put_entry(&ctx(&e, drafty), draft)
            .await
            .unwrap()
            .outcome,
        "created"
    );
}

async fn status_of(pool: &sqlx::PgPool, id: u64) -> String {
    sqlx::query_scalar::<_, String>("SELECT status FROM posts WHERE id = $1")
        .bind(i64::try_from(id).unwrap())
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_key_the_plugin_deleted_comes_back_when_put_again_even_unchanged() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let a = hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
        .await
        .unwrap();
    hostdata::delete_entry(&c, "a.md".into()).await.unwrap();
    assert_eq!(status_of(&e.pool, a.id).await, "trash");
    // A docs group the plan dropped and wants again has the same hash: it
    // must not stay in the trash under its live pages.
    assert_eq!(
        hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
            .await
            .unwrap()
            .outcome,
        "updated"
    );
    assert_eq!(status_of(&e.pool, a.id).await, "published");
    assert_eq!(
        hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
            .await
            .unwrap()
            .outcome,
        "unchanged",
        "the rewrite stored the hash again"
    );
}

#[tokio::test]
async fn an_entry_an_author_trashed_stays_until_its_source_changes() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let a = hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
        .await
        .unwrap();
    vyasa_core::post::PostService::new(vyasa_db::repo::PostsRepo::new(e.pool.clone()))
        .trash(i64::try_from(a.id).unwrap())
        .await
        .unwrap();
    assert_eq!(
        hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
            .await
            .unwrap()
            .outcome,
        "unchanged"
    );
    assert_eq!(
        status_of(&e.pool, a.id).await,
        "trash",
        "the author's removal stands"
    );
    assert_eq!(
        hostdata::put_entry(&c, entry("a.md", None, "A", "h2"))
            .await
            .unwrap()
            .outcome,
        "updated"
    );
    assert_eq!(
        status_of(&e.pool, a.id).await,
        "published",
        "a changed source brings it back"
    );
}

#[tokio::test]
async fn a_detached_key_is_never_written_again() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let a = hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
        .await
        .unwrap();
    vyasa_db::repo::ManagedRepo::new(e.pool.clone())
        .set_detached(i64::try_from(a.id).unwrap(), true)
        .await
        .unwrap();
    let out = hostdata::put_entry(&c, entry("a.md", None, "Overwritten?", "h2"))
        .await
        .unwrap();
    assert_eq!(out.outcome, "detached");
    let title: String = sqlx::query_scalar("SELECT title FROM posts WHERE id = $1")
        .bind(i64::try_from(a.id).unwrap())
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(title, "A");
    hostdata::delete_entry(&c, "a.md".into()).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM posts WHERE id = $1")
        .bind(i64::try_from(a.id).unwrap())
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(
        status, "published",
        "deleting a detached key leaves the page alone"
    );
    assert!(hostdata::list_managed(&c, "managed-doc".into())
        .await
        .unwrap()
        .is_empty());
}

/// A released docs version: its pages were `noindex` and pointed elsewhere;
/// written again without those keys, they must lose them (review of
/// ba768f031, P1), while meta the plugin does not own stays.
#[tokio::test]
async fn a_seo_key_left_out_of_a_later_put_is_removed() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let mut en = entry("next/index.md", None, "Next", "h1");
    en.seo_json = r#"{"noindex":true,"canonical-path":"/docs/a","title":"T"}"#.into();
    let id = i64::try_from(hostdata::put_entry(&c, en).await.unwrap().id).unwrap();
    sqlx::query("UPDATE posts SET meta = meta || '{\"other\":1}'::jsonb WHERE id = $1")
        .bind(id)
        .execute(&e.pool)
        .await
        .unwrap();
    let mut en = entry("next/index.md", None, "Next", "h2");
    en.seo_json = r#"{"title":"T2"}"#.into();
    hostdata::put_entry(&c, en).await.unwrap();
    let meta: serde_json::Value = sqlx::query_scalar("SELECT meta FROM posts WHERE id = $1")
        .bind(id)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert!(meta.get("seo_noindex").is_none(), "{meta}");
    assert!(meta.get("seo_canonical_path").is_none(), "{meta}");
    assert_eq!(meta["seo_title"], "T2");
    assert_eq!(meta["other"], 1, "meta the plugin does not own stays");
}

#[tokio::test]
async fn terms_fields_and_seo_land_where_they_belong() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    sqlx::query(
        "INSERT INTO terms (id, taxonomy, name, slug) VALUES (900, 'category', 'News', 'news')",
    )
    .execute(&e.pool)
    .await
    .unwrap();
    let mut en = entry("a.md", None, "A", "h");
    en.terms = vec!["category:news".into(), "category:created-on-demand".into()];
    en.seo_json = r#"{"canonical-path":"/docs/a","noindex":false,"description":"d"}"#.into();
    let out = hostdata::put_entry(&c, en).await.unwrap();
    let id = i64::try_from(out.id).unwrap();
    let terms: Vec<String> = sqlx::query_scalar("SELECT t.taxonomy || ':' || t.slug FROM term_relationships r JOIN terms t ON t.id = r.term_id WHERE r.post_id = $1 ORDER BY 1").bind(id).fetch_all(&e.pool).await.unwrap();
    assert_eq!(terms, ["category:created-on-demand", "category:news"]);
    let meta: serde_json::Value = sqlx::query_scalar("SELECT meta FROM posts WHERE id = $1")
        .bind(id)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(meta["seo_canonical_path"], "/docs/a");
    assert_eq!(meta["seo_description"], "d");
    let owner: Option<i64> =
        sqlx::query_scalar("SELECT plugin_id FROM plugin_posts WHERE post_id = $1")
            .bind(id)
            .fetch_optional(&e.pool)
            .await
            .unwrap();
    assert_eq!(
        owner,
        Some(e.plugin),
        "ownership recorded as for create-post"
    );
    let row: (String, String, bool) = sqlx::query_as(
        "SELECT ext_key, edit_url, detached FROM managed_entries WHERE post_id = $1",
    )
    .bind(id)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            "a.md".to_owned(),
            "https://github.com/o/r/edit/main/docs/a.md".to_owned(),
            false
        )
    );
}

#[tokio::test]
async fn an_unchanged_entry_left_in_the_wrong_status_is_repaired_but_a_trashed_one_is_not() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    // The 2026-11-19 outage: a root written as a draft, every later sync saw the same hash.
    let mut draft = entry("root.md", None, "Root", "h1");
    draft.status = "draft".into();
    let root = hostdata::put_entry(&c, draft).await.unwrap();
    assert_eq!(root.outcome, "created");
    let status = |id: u64| {
        let pool = e.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT status FROM posts WHERE id = $1")
                .bind(i64::try_from(id).unwrap())
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(status(root.id).await, "draft");
    // The same source, now asked to be published: the status follows and nothing else changes.
    let before: (String, String) =
        sqlx::query_as("SELECT title, updated_at::text FROM posts WHERE id = $1")
            .bind(i64::try_from(root.id).unwrap())
            .fetch_one(&e.pool)
            .await
            .unwrap();
    let fixed = hostdata::put_entry(&c, entry("root.md", None, "Root", "h1"))
        .await
        .unwrap();
    assert_eq!((fixed.outcome.as_str(), fixed.id), ("updated", root.id));
    assert_eq!(status(root.id).await, "published");
    let after_title: String = sqlx::query_scalar("SELECT title FROM posts WHERE id = $1")
        .bind(i64::try_from(root.id).unwrap())
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(after_title, before.0);
    // Now matching: unchanged, no write.
    let again = hostdata::put_entry(&c, entry("root.md", None, "Root", "h1"))
        .await
        .unwrap();
    assert_eq!(again.outcome, "unchanged");
    // A parent left in draft is repaired before its child is written under it.
    let child = hostdata::put_entry(&c, entry("root/c.md", Some("root.md"), "Child", "c1"))
        .await
        .unwrap();
    assert_eq!(child.outcome, "created");
    // Asked to be a draft again (the source says so), a published entry follows.
    let mut back = entry("root.md", None, "Root", "h1");
    back.status = "draft".into();
    assert_eq!(
        hostdata::put_entry(&c, back).await.unwrap().outcome,
        "updated"
    );
    assert_eq!(status(root.id).await, "draft");
    // An entry the plugin itself deleted comes back, in the status asked, when
    // the same source is put again (an author's trash stands: see
    // `an_entry_an_author_trashed_stays_until_its_source_changes`).
    hostdata::delete_entry(&c, "root.md".into()).await.unwrap();
    assert_eq!(status(root.id).await, "trash");
    let mut again_draft = entry("root.md", None, "Root", "h1");
    again_draft.status = "draft".into();
    assert_eq!(
        hostdata::put_entry(&c, again_draft).await.unwrap().outcome,
        "updated"
    );
    assert_eq!(status(root.id).await, "draft");
}

#[tokio::test]
async fn repairing_the_status_of_an_unchanged_entry_needs_the_publish_capability() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let mut draft = entry("a.md", None, "A", "h1");
    draft.status = "draft".into();
    hostdata::put_entry(&c, draft).await.unwrap();
    // `bare` holds neither capability: the check for the requested status comes first, as for any put.
    let denied = hostdata::put_entry(&ctx(&e, e.bare), entry("a.md", None, "A", "h1"))
        .await
        .unwrap_err();
    assert!(denied.contains("capability-denied"), "{denied}");
}

#[tokio::test]
async fn a_scheduled_or_private_entry_is_never_repaired_to_published_or_draft() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    for (i, stored) in ["scheduled", "private"].into_iter().enumerate() {
        for asked in ["published", "draft"] {
            let key = format!("k{i}-{asked}.md");
            let created = hostdata::put_entry(&c, entry(&key, None, "T", "h1"))
                .await
                .unwrap();
            sqlx::query("UPDATE posts SET status = $2 WHERE id = $1")
                .bind(i64::try_from(created.id).unwrap())
                .bind(stored)
                .execute(&e.pool)
                .await
                .unwrap();
            let mut again = entry(&key, None, "T", "h1");
            again.status = asked.into();
            let out = hostdata::put_entry(&c, again).await.unwrap();
            assert_eq!(out.outcome, "unchanged", "{stored} asked as {asked}");
            let now: String = sqlx::query_scalar("SELECT status FROM posts WHERE id = $1")
                .bind(i64::try_from(created.id).unwrap())
                .fetch_one(&e.pool)
                .await
                .unwrap();
            assert_eq!(now, stored);
        }
    }
}

#[tokio::test]
async fn deleting_a_page_already_in_the_trash_spends_no_quota_and_writes_no_audit_row() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
        .await
        .unwrap();
    let deletes = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM plugin_audit WHERE plugin_id = $1 AND detail = 'delete-entry a.md'",
        )
        .bind(e.plugin)
        .fetch_one(&e.pool)
        .await
        .unwrap()
    };
    hostdata::delete_entry(&c, "a.md".into()).await.unwrap();
    let after_first = deletes().await;
    assert_eq!(after_first, 1, "the first delete is a write");
    // A resumed prune deletes the same key again.
    hostdata::delete_entry(&c, "a.md".into()).await.unwrap();
    assert_eq!(
        deletes().await,
        after_first,
        "a page already in the trash costs nothing"
    );
}

#[tokio::test]
async fn an_empty_hash_entry_deleted_by_plugin_comes_back_when_put_again() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let managed = vyasa_db::repo::ManagedRepo::new(e.pool.clone());

    let a = hostdata::put_entry(&c, entry("empty.md", None, "Empty Hash", ""))
        .await
        .unwrap();
    assert_eq!(a.outcome, "created");
    assert_eq!(status_of(&e.pool, a.id).await, "published");

    // Live entry with empty hash is still idempotent.
    assert_eq!(
        hostdata::put_entry(&c, entry("empty.md", None, "Empty Hash", ""))
            .await
            .unwrap()
            .outcome,
        "unchanged"
    );

    hostdata::delete_entry(&c, "empty.md".into()).await.unwrap();
    assert_eq!(status_of(&e.pool, a.id).await, "trash");
    let row = managed.find(e.plugin, "empty.md").await.unwrap().unwrap();
    assert!(row.plugin_deleted);
    assert_eq!(row.source_hash, "");

    // Re-putting the same empty hash brings the plugin-deleted entry back.
    assert_eq!(
        hostdata::put_entry(&c, entry("empty.md", None, "Empty Hash", ""))
            .await
            .unwrap()
            .outcome,
        "updated"
    );
    assert_eq!(status_of(&e.pool, a.id).await, "published");
    let row = managed.find(e.plugin, "empty.md").await.unwrap().unwrap();
    assert!(!row.plugin_deleted);

    // Subsequent empty-hash put on the live entry is unchanged again.
    assert_eq!(
        hostdata::put_entry(&c, entry("empty.md", None, "Empty Hash", ""))
            .await
            .unwrap()
            .outcome,
        "unchanged"
    );
}

#[tokio::test]
async fn admin_restore_then_trash_restores_hash_guard_after_plugin_delete() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let managed = vyasa_db::repo::ManagedRepo::new(e.pool.clone());
    let posts = vyasa_core::post::PostService::new(vyasa_db::repo::PostsRepo::new(e.pool.clone()));

    let a = hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
        .await
        .unwrap();
    let post_id = i64::try_from(a.id).unwrap();

    hostdata::delete_entry(&c, "a.md".into()).await.unwrap();
    assert_eq!(status_of(&e.pool, a.id).await, "trash");
    assert!(
        managed
            .find(e.plugin, "a.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // Editor restores the entry to draft in Admin, then trashes it again.
    posts.restore(post_id).await.unwrap();
    assert_eq!(status_of(&e.pool, a.id).await, "draft");
    let after_restore = managed.find(e.plugin, "a.md").await.unwrap().unwrap();
    assert!(
        !after_restore.plugin_deleted,
        "Admin restore clears plugin_deleted"
    );
    assert_eq!(
        after_restore.source_hash, "h1",
        "original source_hash is preserved for the hash rule"
    );

    posts.trash(post_id).await.unwrap();
    assert_eq!(status_of(&e.pool, a.id).await, "trash");
    assert!(
        !managed
            .find(e.plugin, "a.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // Same-hash put now respects the author's trash and stays in the trash.
    assert_eq!(
        hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
            .await
            .unwrap()
            .outcome,
        "unchanged"
    );
    assert_eq!(status_of(&e.pool, a.id).await, "trash");

    // A changed source hash still brings it back.
    assert_eq!(
        hostdata::put_entry(&c, entry("a.md", None, "A", "h2"))
            .await
            .unwrap()
            .outcome,
        "updated"
    );
    assert_eq!(status_of(&e.pool, a.id).await, "published");
}

#[tokio::test]
async fn concurrent_put_and_delete_on_same_key_stay_consistent() {
    let e = setup().await;
    let managed = vyasa_db::repo::ManagedRepo::new(e.pool.clone());

    let c = ctx(&e, e.plugin);
    let created = hostdata::put_entry(&c, entry("race.md", None, "Race", "h1"))
        .await
        .unwrap();

    // 1. Cross-connection advisory lock: holding `lock_key` directly blocks a
    // concurrent `delete_entry` until the lock transaction releases.
    let held = managed.lock_key(e.plugin, "race.md").await.unwrap();
    let pool_bg = e.pool.clone();
    let plugin_id = e.plugin;
    let del_handle = tokio::spawn(async move {
        let broker_bg = Broker::new(
            vyasa_db::repo::PluginsRepo::new(pool_bg.clone()),
            pool_bg.clone(),
        );
        let c_bg = Ctx {
            broker: &broker_bg,
            pool: &pool_bg,
            plugin_id,
            task: true,
        };
        hostdata::delete_entry(&c_bg, "race.md".into()).await
    });

    // Wait until the spawned delete is queued on the Postgres advisory lock.
    let mut waiting_on_lock = false;
    for _ in 0..40 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity
             WHERE datname = current_database()
               AND pid <> pg_backend_pid()
               AND wait_event_type = 'Lock'
               AND wait_event = 'advisory'
               AND query LIKE '%managed_entry:%'",
        )
        .fetch_one(&e.pool)
        .await
        .unwrap();
        if waiting > 0 {
            waiting_on_lock = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        waiting_on_lock,
        "delete_entry should wait on the (plugin, key) advisory lock"
    );
    assert_eq!(status_of(&e.pool, created.id).await, "published");
    held.release().await;
    del_handle.await.unwrap().unwrap();
    assert_eq!(status_of(&e.pool, created.id).await, "trash");
    assert!(
        managed
            .find(e.plugin, "race.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // 2. Overlapping put + delete tasks on the same key always finish in a
    // coherent `(status, plugin_deleted)` pair.
    for round in 0..6 {
        let hash = format!("h-round-{round}");
        let p_c = ctx(&e, e.plugin);
        let d_c = ctx(&e, e.plugin);
        let (put_res, del_res) = tokio::join!(
            hostdata::put_entry(&p_c, entry("race.md", None, "Race", &hash)),
            hostdata::delete_entry(&d_c, "race.md".into()),
        );
        put_res.unwrap();
        del_res.unwrap();

        let status = status_of(&e.pool, created.id).await;
        let row = managed.find(e.plugin, "race.md").await.unwrap().unwrap();
        match status.as_str() {
            "trash" => assert!(
                row.plugin_deleted,
                "round {round}: trashed entry must have plugin_deleted = true"
            ),
            "published" => assert!(
                !row.plugin_deleted && row.source_hash == hash,
                "round {round}: live entry must have plugin_deleted = false and updated hash"
            ),
            other => panic!("unexpected status {other} in round {round}"),
        }
    }
}

#[tokio::test]
async fn put_and_delete_work_on_a_single_connection_pool() {
    let e = setup().await;
    let one_conn = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(e._db.url())
        .await
        .unwrap();
    let broker = Broker::new(
        vyasa_db::repo::PluginsRepo::new(one_conn.clone()),
        one_conn.clone(),
    );
    let c = Ctx {
        broker: &broker,
        pool: &one_conn,
        plugin_id: e.plugin,
        task: true,
    };
    let managed = vyasa_db::repo::ManagedRepo::new(one_conn.clone());

    let created = hostdata::put_entry(&c, entry("single.md", None, "Single", "h1"))
        .await
        .unwrap();
    assert_eq!(created.outcome, "created");
    assert_eq!(status_of(&one_conn, created.id).await, "published");

    // Idempotent put on 1-connection pool.
    let same = hostdata::put_entry(&c, entry("single.md", None, "Single", "h1"))
        .await
        .unwrap();
    assert_eq!(same.outcome, "unchanged");

    // Status-only repair on 1-connection pool.
    let mut as_draft = entry("single.md", None, "Single", "h1");
    as_draft.status = "draft".into();
    assert_eq!(
        hostdata::put_entry(&c, as_draft).await.unwrap().outcome,
        "updated"
    );
    assert_eq!(status_of(&one_conn, created.id).await, "draft");

    // Full update with new hash on 1-connection pool.
    assert_eq!(
        hostdata::put_entry(&c, entry("single.md", None, "Single v2", "h2"))
            .await
            .unwrap()
            .outcome,
        "updated"
    );
    assert_eq!(status_of(&one_conn, created.id).await, "published");

    // Delete and restore on 1-connection pool.
    hostdata::delete_entry(&c, "single.md".into())
        .await
        .unwrap();
    assert_eq!(status_of(&one_conn, created.id).await, "trash");
    assert!(
        managed
            .find(e.plugin, "single.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // Retried delete is a no-op.
    hostdata::delete_entry(&c, "single.md".into())
        .await
        .unwrap();
    assert_eq!(status_of(&one_conn, created.id).await, "trash");
    assert!(
        managed
            .find(e.plugin, "single.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // Same-hash put restores out of trash on 1-connection pool.
    assert_eq!(
        hostdata::put_entry(&c, entry("single.md", None, "Single v2", "h2"))
            .await
            .unwrap()
            .outcome,
        "updated"
    );
    assert_eq!(status_of(&one_conn, created.id).await, "published");
    assert!(
        !managed
            .find(e.plugin, "single.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    one_conn.close().await;
}

#[tokio::test]
async fn delete_commits_trash_and_plugin_deleted_atomically_and_preserves_author_trash() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let managed = vyasa_db::repo::ManagedRepo::new(e.pool.clone());
    let posts = vyasa_core::post::PostService::new(vyasa_db::repo::PostsRepo::new(e.pool.clone()));

    // 1. Author-trashed entry stays a no-op under delete_entry (flag remains false).
    let author_entry = hostdata::put_entry(&c, entry("author.md", None, "Author", "h1"))
        .await
        .unwrap();
    posts
        .trash(i64::try_from(author_entry.id).unwrap())
        .await
        .unwrap();
    assert_eq!(status_of(&e.pool, author_entry.id).await, "trash");
    assert!(
        !managed
            .find(e.plugin, "author.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    hostdata::delete_entry(&c, "author.md".into())
        .await
        .unwrap();
    let author_row = managed.find(e.plugin, "author.md").await.unwrap().unwrap();
    assert!(
        !author_row.plugin_deleted,
        "author trash must keep flag false"
    );
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plugin_audit WHERE plugin_id = $1 AND detail = 'delete-entry author.md'",
    )
    .bind(e.plugin)
    .fetch_one(&e.pool)
    .await
    .unwrap();
    assert_eq!(audit_count, 0, "author-trashed entry spends no write quota");
    assert_eq!(
        hostdata::put_entry(&c, entry("author.md", None, "Author", "h1"))
            .await
            .unwrap()
            .outcome,
        "unchanged"
    );
    assert_eq!(status_of(&e.pool, author_entry.id).await, "trash");

    // 2. An interrupted delete transaction (rolled back between status=trash and
    // mark_plugin_deleted_in) leaves neither trash nor plugin_deleted behind.
    let atomic_entry = hostdata::put_entry(&c, entry("atomic.md", None, "Atomic", "h1"))
        .await
        .unwrap();
    let post_id = i64::try_from(atomic_entry.id).unwrap();
    {
        let mut tx = e.pool.begin().await.unwrap();
        vyasa_db::repo::ManagedRepo::lock_key_in(&mut tx, e.plugin, "atomic.md")
            .await
            .unwrap();
        vyasa_core::post::PostService::update_managed_in(
            &mut tx,
            post_id,
            vyasa_core::post::UpdatePost {
                status: Some(vyasa_db::content_models::PostStatus::Trash),
                ..vyasa_core::post::UpdatePost::default()
            },
            None,
            false,
        )
        .await
        .unwrap();
        // Simulated interruption before `mark_plugin_deleted_in` and commit.
        tx.rollback().await.unwrap();
    }
    assert_eq!(
        status_of(&e.pool, atomic_entry.id).await,
        "published",
        "rolled-back delete cannot leave status=trash with plugin_deleted=false"
    );
    assert!(
        !managed
            .find(e.plugin, "atomic.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // Running delete_entry commits both status=trash and plugin_deleted=true together.
    hostdata::delete_entry(&c, "atomic.md".into())
        .await
        .unwrap();
    assert_eq!(status_of(&e.pool, atomic_entry.id).await, "trash");
    assert!(
        managed
            .find(e.plugin, "atomic.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );
}

#[tokio::test]
async fn restore_with_invalid_slug_keeps_plugin_deleted_and_retry_fails_the_same_way() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let managed = vyasa_db::repo::ManagedRepo::new(e.pool.clone());

    let a = hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
        .await
        .unwrap();
    hostdata::delete_entry(&c, "a.md".into()).await.unwrap();
    assert_eq!(status_of(&e.pool, a.id).await, "trash");
    assert!(
        managed
            .find(e.plugin, "a.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // Attempting to restore with a slug that normalises to empty must roll back
    // completely: no intermediate Draft status, and plugin_deleted stays true.
    let mut bad = entry("a.md", None, "A", "h1");
    bad.slug = "!!!".into();
    let err1 = hostdata::put_entry(&c, bad.clone()).await.unwrap_err();
    assert!(
        err1.contains("slug must not be empty"),
        "unexpected error: {err1}"
    );
    assert_eq!(
        status_of(&e.pool, a.id).await,
        "trash",
        "failed restore must not leave the post in draft"
    );
    assert!(
        managed
            .find(e.plugin, "a.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted,
        "failed restore must keep plugin_deleted = true"
    );

    // Retrying the exact same bad payload must fail the same way rather than
    // falling into the same-hash status-only branch.
    let err2 = hostdata::put_entry(&c, bad).await.unwrap_err();
    assert_eq!(err2, err1);
    assert_eq!(status_of(&e.pool, a.id).await, "trash");
    assert!(
        managed
            .find(e.plugin, "a.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );

    // Supplying a valid slug restores the entry cleanly and clears plugin_deleted.
    let mut fixed = entry("a.md", None, "A", "h1");
    fixed.slug = "a-restored".into();
    let restored = hostdata::put_entry(&c, fixed).await.unwrap();
    assert_eq!(restored.outcome, "updated");
    assert_eq!(status_of(&e.pool, a.id).await, "published");
    let slug: String = sqlx::query_scalar("SELECT slug FROM posts WHERE id = $1")
        .bind(i64::try_from(a.id).unwrap())
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(slug, "a-restored");
    assert!(
        !managed
            .find(e.plugin, "a.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );
}

#[tokio::test]
async fn restoring_trashed_entry_to_draft_with_new_content_emits_both_restored_and_updated() {
    use vyasa_core::events::{self, Event};

    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let created = hostdata::put_entry(&c, entry("draft-restore.md", None, "V1", "h1"))
        .await
        .unwrap();
    let post_id = i64::try_from(created.id).unwrap();
    hostdata::delete_entry(&c, "draft-restore.md".into())
        .await
        .unwrap();

    let mut rx = events::subscribe();
    let mut restored_draft = entry("draft-restore.md", None, "V2", "h2");
    restored_draft.status = "draft".into();
    restored_draft.blocks_json =
        r#"[{"kind":"paragraph","attrs":{"text":"rewritten"},"children":[]}]"#.into();
    let out = hostdata::put_entry(&c, restored_draft).await.unwrap();
    assert_eq!(out.outcome, "updated");
    assert_eq!(status_of(&e.pool, created.id).await, "draft");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut seen_restored = false;
    let mut seen_updated = false;
    while !(seen_restored && seen_updated) {
        let Some(remaining) = deadline.checked_duration_since(tokio::time::Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(ev)) => match ev {
                Event::Restored(r) if r.post_id == post_id => seen_restored = true,
                Event::Updated(u) if u.post_id == post_id => seen_updated = true,
                _ => {}
            },
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) | Err(_) => break,
        }
    }
    assert!(seen_restored, "expected Event::Restored for post {post_id}");
    assert!(seen_updated, "expected Event::Updated for post {post_id}");
}

#[tokio::test]
async fn admin_restore_and_retrash_during_put_window_keeps_author_trash() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let posts = vyasa_db::repo::PostsRepo::new(e.pool.clone());
    let managed = vyasa_db::repo::ManagedRepo::new(e.pool.clone());

    let created = hostdata::put_entry(&c, entry("window.md", None, "Title", "h1"))
        .await
        .unwrap();
    let post_id = i64::try_from(created.id).unwrap();
    hostdata::delete_entry(&c, "window.md".into())
        .await
        .unwrap();

    // Hold a row lock on the post and clear `plugin_deleted` while keeping
    // status = 'trash' (simulating an Admin restore + re-trash between the
    // put pre-read/lock_key_in and `PostsRepo::get_for_update_in`).
    let mut tx2 = e.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM posts WHERE id = $1 FOR UPDATE")
        .bind(post_id)
        .fetch_one(&mut *tx2)
        .await
        .unwrap();

    let bg_pool = e.pool.clone();
    let bg_broker = Broker::new(
        vyasa_db::repo::PluginsRepo::new(bg_pool.clone()),
        bg_pool.clone(),
    );
    let plugin_id = e.plugin;
    let put_task = tokio::spawn(async move {
        let bg_ctx = Ctx {
            broker: &bg_broker,
            pool: &bg_pool,
            plugin_id,
            task: true,
        };
        hostdata::put_entry(&bg_ctx, entry("window.md", None, "Title", "h1")).await
    });

    let mut waiting = false;
    for _ in 0..40 {
        let locked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND wait_event_type = 'Lock'
                   AND query LIKE '%FROM posts WHERE id = $1 FOR UPDATE%'
             )",
        )
        .fetch_one(&e.pool)
        .await
        .unwrap();
        if locked {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(waiting, "put_entry must block on post lock");

    sqlx::query("UPDATE managed_entries SET plugin_deleted = FALSE WHERE post_id = $1")
        .bind(post_id)
        .execute(&mut *tx2)
        .await
        .unwrap();
    tx2.commit().await.unwrap();

    let res = put_task.await.unwrap().unwrap();
    assert_eq!(
        res.outcome, "unchanged",
        "re-reading plugin_deleted after post lock must keep author trash"
    );
    assert_eq!(status_of(&e.pool, created.id).await, "trash");
    assert!(
        !managed
            .find(e.plugin, "window.md")
            .await
            .unwrap()
            .unwrap()
            .plugin_deleted
    );
    let _ = posts;
}

#[tokio::test]
async fn author_detach_during_put_window_prevents_overwrite() {
    let e = setup().await;
    let c = ctx(&e, e.plugin);

    let created = hostdata::put_entry(&c, entry("detach-race.md", None, "Original", "h1"))
        .await
        .unwrap();
    let post_id = i64::try_from(created.id).unwrap();

    let mut tx2 = e.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM posts WHERE id = $1 FOR UPDATE")
        .bind(post_id)
        .fetch_one(&mut *tx2)
        .await
        .unwrap();

    let bg_pool = e.pool.clone();
    let bg_broker = Broker::new(
        vyasa_db::repo::PluginsRepo::new(bg_pool.clone()),
        bg_pool.clone(),
    );
    let plugin_id = e.plugin;
    let put_task = tokio::spawn(async move {
        let bg_ctx = Ctx {
            broker: &bg_broker,
            pool: &bg_pool,
            plugin_id,
            task: true,
        };
        hostdata::put_entry(&bg_ctx, entry("detach-race.md", None, "Overwritten", "h2")).await
    });

    let mut waiting = false;
    for _ in 0..40 {
        let locked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND wait_event_type = 'Lock'
                   AND query LIKE '%FROM posts WHERE id = $1 FOR UPDATE%'
             )",
        )
        .fetch_one(&e.pool)
        .await
        .unwrap();
        if locked {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(waiting, "put_entry must block on post lock");

    sqlx::query("UPDATE managed_entries SET detached = TRUE WHERE post_id = $1")
        .bind(post_id)
        .execute(&mut *tx2)
        .await
        .unwrap();
    tx2.commit().await.unwrap();

    let res = put_task.await.unwrap().unwrap();
    assert_eq!(res.outcome, "detached");
    let title: String = sqlx::query_scalar("SELECT title FROM posts WHERE id = $1")
        .bind(post_id)
        .fetch_one(&e.pool)
        .await
        .unwrap();
    assert_eq!(
        title, "Original",
        "detached entry must not be overwritten by concurrent put"
    );
}

#[tokio::test]
async fn concurrent_hash_mismatch_publish_still_enforces_required_fields() {
    use vyasa_db::repo::{ContentFieldsRepo, NewContentField};

    let e = setup().await;
    let c = ctx(&e, e.plugin);
    ContentFieldsRepo::new(e.pool.clone())
        .insert(&NewContentField {
            type_slug: "managed-doc",
            key: "summary",
            label: "Summary",
            help: "",
            kind: "text",
            required: true,
            options: serde_json::json!({}),
        })
        .await
        .unwrap();

    // Start with a valid Draft entry carrying the required `summary` field and hash `h1`.
    let mut initial = entry("req.md", None, "Req", "h1");
    initial.status = "draft".into();
    initial.fields_json = r#"{"summary":"present"}"#.into();
    let created = hostdata::put_entry(&c, initial).await.unwrap();
    let post_id = i64::try_from(created.id).unwrap();

    // Process A tries same-hash repair Draft -> Published with `fields_json = "{}"`,
    // which pre-checks OK because `stored` has `summary`. Hold post lock while
    // updating the row to a new hash `h2` without `summary`.
    let mut tx2 = e.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM posts WHERE id = $1 FOR UPDATE")
        .bind(post_id)
        .fetch_one(&mut *tx2)
        .await
        .unwrap();

    let bg_pool = e.pool.clone();
    let bg_broker = Broker::new(
        vyasa_db::repo::PluginsRepo::new(bg_pool.clone()),
        bg_pool.clone(),
    );
    let plugin_id = e.plugin;
    let publish_task = tokio::spawn(async move {
        let bg_ctx = Ctx {
            broker: &bg_broker,
            pool: &bg_pool,
            plugin_id,
            task: true,
        };
        let mut publish_req = entry("req.md", None, "Req", "h1");
        publish_req.status = "published".into();
        publish_req.fields_json = "{}".into();
        hostdata::put_entry(&bg_ctx, publish_req).await
    });

    let mut waiting = false;
    for _ in 0..40 {
        let locked: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM pg_stat_activity
                 WHERE datname = current_database()
                   AND wait_event_type = 'Lock'
                   AND query LIKE '%FROM posts WHERE id = $1 FOR UPDATE%'
             )",
        )
        .fetch_one(&e.pool)
        .await
        .unwrap();
        if locked {
            waiting = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(waiting, "publish_task must block on post lock");

    sqlx::query("UPDATE posts SET meta = '{}'::jsonb WHERE id = $1")
        .bind(post_id)
        .execute(&mut *tx2)
        .await
        .unwrap();
    sqlx::query("UPDATE managed_entries SET source_hash = 'h2' WHERE post_id = $1")
        .bind(post_id)
        .execute(&mut *tx2)
        .await
        .unwrap();
    tx2.commit().await.unwrap();

    let err = publish_task.await.unwrap().unwrap_err();
    assert!(
        err.contains("Summary is required"),
        "expected required-field refusal on hash mismatch publish, got: {err}"
    );
    assert_eq!(
        status_of(&e.pool, created.id).await,
        "draft",
        "missing required field must prevent publishing"
    );
}

#[tokio::test]
async fn list_managed_omits_plugin_deleted_entries_while_preserving_opaque_hashes() {
    use vyasa_core::post::PostService;
    use vyasa_db::repo::PostsRepo;

    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let posts = PostService::new(PostsRepo::new(e.pool.clone()));

    hostdata::put_entry(&c, entry("live.md", None, "Live", "h-live"))
        .await
        .unwrap();
    hostdata::put_entry(
        &c,
        entry("opaque.md", None, "Opaque", "plugin-deleted:custom-hash"),
    )
    .await
    .unwrap();
    let author = hostdata::put_entry(&c, entry("author.md", None, "Author", "h-author"))
        .await
        .unwrap();
    posts
        .trash(i64::try_from(author.id).unwrap())
        .await
        .unwrap();
    hostdata::put_entry(&c, entry("pruned.md", None, "Pruned", "h-pruned"))
        .await
        .unwrap();
    hostdata::delete_entry(&c, "pruned.md".into())
        .await
        .unwrap();

    let listed = hostdata::list_managed(&c, "managed-doc".into())
        .await
        .unwrap();
    let by_key: std::collections::BTreeMap<String, String> =
        listed.into_iter().map(|m| (m.key, m.source_hash)).collect();
    assert_eq!(by_key.get("live.md").map(String::as_str), Some("h-live"));
    assert_eq!(
        by_key.get("opaque.md").map(String::as_str),
        Some("plugin-deleted:custom-hash"),
        "opaque hashes resembling a prefix must be preserved verbatim"
    );
    assert_eq!(
        by_key.get("author.md").map(String::as_str),
        Some("h-author")
    );
    assert_eq!(
        by_key.get("pruned.md"),
        None,
        "plugin-deleted entry must be omitted from list_managed so equality-skipping callers re-submit it"
    );

    // A returning entry whose new hash literally equals `plugin-deleted:h-pruned`
    // is still restored and then listed with its exact opaque hash.
    let res = hostdata::put_entry(
        &c,
        entry(
            "pruned.md",
            None,
            "Pruned Restored",
            "plugin-deleted:h-pruned",
        ),
    )
    .await
    .unwrap();
    assert_eq!(res.outcome, "updated");
    assert_eq!(status_of(&e.pool, res.id).await, "published");
    let listed_after = hostdata::list_managed(&c, "managed-doc".into())
        .await
        .unwrap();
    let after_by_key: std::collections::BTreeMap<String, String> = listed_after
        .into_iter()
        .map(|m| (m.key, m.source_hash))
        .collect();
    assert_eq!(
        after_by_key.get("pruned.md").map(String::as_str),
        Some("plugin-deleted:h-pruned")
    );
}

#[tokio::test]
async fn find_with_post_reads_plugin_deleted_and_status_from_one_snapshot() {
    use vyasa_db::content_models::PostStatus;
    use vyasa_db::repo::{ManagedRepo, PostUpdate, PostsRepo};

    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let created = hostdata::put_entry(&c, entry("snap.md", None, "Snap", "h1"))
        .await
        .unwrap();
    let post_id = i64::try_from(created.id).unwrap();
    let managed = ManagedRepo::new(e.pool.clone());

    // Simulate a concurrent `delete-entry` transaction that has written both
    // `posts.status = 'trash'` and `plugin_deleted = TRUE` but not committed yet.
    let mut del_tx = e.pool.begin().await.unwrap();
    PostsRepo::update_in(
        &mut del_tx,
        &PostUpdate {
            id: post_id,
            status: Some(PostStatus::Trash),
            slug: None,
            title: None,
            content: None,
            excerpt: None,
            parent_id: None,
            position: None,
            meta: None,
            fields: None,
            clear_schedule: false,
            scheduled_for: None,
            password_hash: None,
            term_ids: None,
            expect_status: None,
            touch_updated_at: false,
            layout: None,
        },
        false,
    )
    .await
    .unwrap();
    ManagedRepo::mark_plugin_deleted_in(&mut del_tx, post_id)
        .await
        .unwrap();

    // Before commit, `find_with_post` sees a single consistent snapshot of both
    // tables (`plugin_deleted = false` with `Published`), never a mixed view.
    let before = managed
        .find_with_post(e.plugin, "snap.md")
        .await
        .unwrap()
        .expect("snapshot exists");
    assert!(!before.managed.plugin_deleted);
    assert_eq!(before.post_status, PostStatus::Published);

    del_tx.commit().await.unwrap();

    let after = managed
        .find_with_post(e.plugin, "snap.md")
        .await
        .unwrap()
        .expect("snapshot exists after commit");
    assert!(after.managed.plugin_deleted);
    assert_eq!(after.post_status, PostStatus::Trash);
}

#[tokio::test]
async fn restoring_trashed_entry_allows_self_reference_but_rejects_other_trashed_entry() {
    use vyasa_db::repo::{ContentFieldsRepo, NewContentField};

    let e = setup().await;
    let c = ctx(&e, e.plugin);
    ContentFieldsRepo::new(e.pool.clone())
        .insert(&NewContentField {
            type_slug: "managed-doc",
            key: "related",
            label: "Related",
            help: "",
            kind: "entry",
            required: false,
            options: serde_json::json!({}),
        })
        .await
        .unwrap();

    let a = hostdata::put_entry(&c, entry("a.md", None, "A", "h1"))
        .await
        .unwrap();
    let b = hostdata::put_entry(&c, entry("b.md", None, "B", "h1"))
        .await
        .unwrap();
    let a_id = i64::try_from(a.id).unwrap();
    let b_id = i64::try_from(b.id).unwrap();

    hostdata::delete_entry(&c, "a.md".into()).await.unwrap();
    hostdata::delete_entry(&c, "b.md".into()).await.unwrap();

    // Restoring A with a new hash and a changed entry-reference field pointing at
    // an unrelated trashed entry B must still fail.
    let mut bad_restore = entry("a.md", None, "A", "h2");
    bad_restore.fields_json = format!(r#"{{"related":{b_id}}}"#);
    let err = hostdata::put_entry(&c, bad_restore).await.unwrap_err();
    assert!(err.contains("is in the trash"), "got: {err}");
    assert_eq!(status_of(&e.pool, a.id).await, "trash");

    // Restoring A with a self-reference to A itself must succeed and restore A.
    let mut self_restore = entry("a.md", None, "A", "h2");
    self_restore.status = "draft".into();
    self_restore.fields_json = format!(r#"{{"related":{a_id}}}"#);
    let res = hostdata::put_entry(&c, self_restore).await.unwrap();
    assert_eq!(res.outcome, "updated");
    assert_eq!(status_of(&e.pool, a.id).await, "draft");

    let stored_related: i64 =
        sqlx::query_scalar("SELECT (meta->'fields'->>'related')::bigint FROM posts WHERE id = $1")
            .bind(a_id)
            .fetch_one(&e.pool)
            .await
            .unwrap();
    assert_eq!(stored_related, a_id);
}

#[tokio::test]
async fn plugin_parent_rename_and_concurrent_move_keep_lock_order_and_emit_prior_paths() {
    use vyasa_core::events::{self, Event};
    use vyasa_core::post::{hierarchy, PostService};
    use vyasa_db::content_models::PostType;
    use vyasa_db::repo::PostsRepo;

    let e = setup().await;
    let c = ctx(&e, e.plugin);
    let posts = PostService::new(PostsRepo::new(e.pool.clone()));
    let ty = PostType::parse("managed-doc").unwrap();

    let mut parent_in = entry("sec.md", None, "Section", "p-h1");
    parent_in.slug = "old-sec".into();
    let parent = hostdata::put_entry(&c, parent_in).await.unwrap();
    let parent_id = i64::try_from(parent.id).unwrap();

    let mut target_in = entry("other.md", None, "Other", "o-h1");
    target_in.slug = "other".into();
    let target = hostdata::put_entry(&c, target_in).await.unwrap();
    let target_id = i64::try_from(target.id).unwrap();

    let mut kid_ids = Vec::new();
    for i in 1..=3 {
        let mut kid_in = entry(
            &format!("sec/k{i}.md"),
            Some("sec.md"),
            &format!("Kid {i}"),
            "k-h1",
        );
        kid_in.slug = format!("k{i}");
        kid_in.position = i * 10;
        let kid = hostdata::put_entry(&c, kid_in).await.unwrap();
        kid_ids.push(i64::try_from(kid.id).unwrap());
    }

    let watched: std::collections::HashSet<i64> = std::iter::once(parent_id)
        .chain(kid_ids.iter().copied())
        .collect();
    let mut rx = events::subscribe();

    // Renaming the parent through `put_entry` emits 1 `listing_changed: true` on
    // the parent and `listing_changed: false` + prior paths on the 3 children.
    let mut rename_in = entry("sec.md", None, "Section", "p-h2");
    rename_in.slug = "new-sec".into();
    hostdata::put_entry(&c, rename_in).await.unwrap();

    let mut rename_events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let Event::Updated(u) = ev {
            if watched.contains(&u.post_id) {
                rename_events.push(u);
            }
        }
    }
    assert_eq!(rename_events.len(), 4, "{rename_events:?}");
    let parent_ev = rename_events
        .iter()
        .find(|u| u.post_id == parent_id)
        .expect("parent updated event");
    assert!(parent_ev.listing_changed);
    assert!(parent_ev.was_public);
    assert_eq!(parent_ev.prior_public_path.as_deref(), Some("old-sec"));
    for (idx, kid_id) in kid_ids.iter().enumerate() {
        let ev = rename_events
            .iter()
            .find(|u| u.post_id == *kid_id)
            .expect("kid updated event");
        assert!(
            !ev.listing_changed,
            "descendant must have listing_changed=false"
        );
        assert!(ev.was_public);
        assert_eq!(
            ev.prior_public_path.as_deref(),
            Some(format!("old-sec/k{}", idx + 1).as_str())
        );
    }

    // Concurrent plugin parent rename (`put_entry`) and Admin tree move (`move_entries`)
    // take `lock_tree_in` before row locks and complete without deadlocking.
    for round in 0..4 {
        let slug = format!("race-sec-{round}");
        let mut p_in = entry("sec.md", None, "Section", &format!("race-h-{round}"));
        p_in.slug = slug;
        let bg_pool = e.pool.clone();
        let bg_broker = Broker::new(
            vyasa_db::repo::PluginsRepo::new(bg_pool.clone()),
            bg_pool.clone(),
        );
        let plugin_id = e.plugin;
        let put_fut = tokio::spawn(async move {
            let bg_ctx = Ctx {
                broker: &bg_broker,
                pool: &bg_pool,
                plugin_id,
                task: true,
            };
            hostdata::put_entry(&bg_ctx, p_in).await
        });
        let moves = [hierarchy::Move {
            id: target_id,
            parent_id: None,
            position: (round + 1) * 20,
        }];
        let move_fut = posts.move_entries(ty, &moves);
        let (put_res, move_res) = tokio::join!(put_fut, move_fut);
        put_res.unwrap().unwrap();
        move_res.unwrap();
    }

    // `delete_entry` on a published entry emits `Trashed` with `was_public: true`
    // and its committed `prior_public_path`.
    while rx.try_recv().is_ok() {}
    hostdata::delete_entry(&c, "other.md".into()).await.unwrap();
    let mut trashed = None;
    while let Ok(ev) = rx.try_recv() {
        if let Event::Trashed(t) = ev {
            if t.post_id == target_id {
                trashed = Some(t);
            }
        }
    }
    let trashed = trashed.expect("trashed event");
    assert!(trashed.was_public);
    assert_eq!(trashed.prior_public_path.as_deref(), Some("other"));
}
