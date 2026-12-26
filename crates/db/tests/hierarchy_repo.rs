//! The repository half of hierarchical post types: sibling-unique slugs
//! through a materialised path, atomic subtree moves, path lookups.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use vyasa_common::AppError;
use vyasa_db::content_models::{PostStatus, PostType};
use vyasa_db::repo::posts::{PostUpdate, TreeChange, TreeSnapshot};
use vyasa_db::repo::{NewPost, PostsRepo};
use vyasa_testkit::TestDb;

async fn seed_author(pool: &sqlx::PgPool) {
    sqlx::query(
        "INSERT INTO users (id, email, username, display_name, password_hash, role)
         VALUES (1, 'h@example.com', 'h', 'H', 'x', 'admin')",
    )
    .execute(pool)
    .await
    .expect("user");
}

fn guide() -> PostType {
    let t = PostType::register("guide-repo").expect("register");
    PostType::set_traits("guide-repo", true, None).expect("traits");
    t
}

fn new(id: i64, slug: &str, parent: Option<i64>, prefix: Option<&str>, ty: PostType) -> NewPost {
    NewPost {
        id,
        post_type: ty,
        status: PostStatus::Published,
        slug: slug.to_owned(),
        title: slug.to_owned(),
        content: serde_json::json!({"schema_version": 1, "blocks": []}),
        excerpt: None,
        author_id: 1,
        parent_id: parent,
        meta: serde_json::json!({}),
        published_at: None,
        scheduled_for: None,
        password_hash: None,
        layout: None,
        position: 0,
        path_prefix: prefix.map(str::to_owned),
    }
}

#[tokio::test]
async fn type_traits_say_whether_a_type_nests_and_where_it_lives() {
    let t = PostType::register("traits-probe").expect("register");
    assert!(!t.is_hierarchical());
    assert_eq!(t.base(), "traits-probe");
    PostType::set_traits("traits-probe", true, Some("probe-docs")).expect("traits");
    assert!(t.is_hierarchical());
    assert_eq!(t.base(), "probe-docs");
    assert_eq!(PostType::find_by_base("probe-docs"), Some(t));
    assert_eq!(
        PostType::find_by_base("traits-probe"),
        None,
        "the base replaces the slug as the address"
    );
    PostType::clear_traits("traits-probe");
    assert!(!t.is_hierarchical());
    assert_eq!(PostType::find_by_base("traits-probe"), Some(t));
    // Built-ins are their own base and never hierarchical.
    assert!(!PostType::Post.is_hierarchical());
    assert_eq!(PostType::Page.base(), "page");
    assert!(PostType::set_traits("post", true, None).is_err());
    assert!(PostType::set_traits("Bad Base", false, Some("x y")).is_err());
}

#[tokio::test]
async fn cousins_may_share_a_slug_but_siblings_get_a_suffix() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    let a = repo
        .insert_with_unique_slug(&new(10, "guides", None, Some(""), ty), None)
        .await
        .unwrap();
    let b = repo
        .insert_with_unique_slug(&new(11, "api", None, Some(""), ty), None)
        .await
        .unwrap();
    assert_eq!(
        (a.path.as_deref(), b.path.as_deref()),
        (Some("guides"), Some("api"))
    );
    let x1 = repo
        .insert_with_unique_slug(&new(12, "install", Some(10), Some("guides/"), ty), None)
        .await
        .unwrap();
    let x2 = repo
        .insert_with_unique_slug(&new(13, "install", Some(11), Some("api/"), ty), None)
        .await
        .unwrap();
    assert_eq!(x1.slug, "install");
    assert_eq!(x2.slug, "install");
    assert_eq!(x2.path.as_deref(), Some("api/install"));
    let x3 = repo
        .insert_with_unique_slug(&new(14, "install", Some(10), Some("guides/"), ty), None)
        .await
        .unwrap();
    assert_eq!(x3.slug, "install-2");
    assert_eq!(x3.path.as_deref(), Some("guides/install-2"));
}

#[tokio::test]
async fn non_hierarchical_rows_keep_the_old_rule() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    repo.insert(&new(1, "hello", None, None, PostType::Post))
        .await
        .unwrap();
    let again = repo
        .insert(&new(2, "hello", None, None, PostType::Post))
        .await;
    assert!(matches!(again, Err(AppError::Conflict { .. })), "{again:?}");
    // A trashed row frees the slug, as before.
    sqlx::query("UPDATE posts SET status = 'trash' WHERE id = 1")
        .execute(db.pool())
        .await
        .unwrap();
    repo.insert(&new(3, "hello", None, None, PostType::Post))
        .await
        .unwrap();
    let row = repo.get(3).await.unwrap();
    assert_eq!((row.position, row.path), (0, None));
}

#[tokio::test]
async fn apply_tree_can_swap_two_entries() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    for (id, slug, parent, prefix) in [
        (20, "a", None, ""),
        (21, "b", None, ""),
        (22, "x", Some(20), "a/"),
        (23, "x", Some(21), "b/"),
    ] {
        repo.insert_with_unique_slug(&new(id, slug, parent, Some(prefix), ty), None)
            .await
            .unwrap();
    }
    // x moves from a to b and the other x from b to a: for an instant both
    // would be `b/x`, so the repository must not write them one by one.
    repo.apply_tree(
        ty,
        &[
            TreeChange {
                id: 22,
                parent_id: Some(21),
                position: 10,
                path: "b/x".into(),
            },
            TreeChange {
                id: 23,
                parent_id: Some(20),
                position: 10,
                path: "a/x".into(),
            },
        ],
    )
    .await
    .unwrap();
    assert_eq!(repo.get(22).await.unwrap().path.as_deref(), Some("b/x"));
    assert_eq!(repo.get(23).await.unwrap().path.as_deref(), Some("a/x"));
    assert_eq!(repo.get(23).await.unwrap().parent_id, Some(20));
}

#[tokio::test]
async fn apply_tree_refuses_a_collision_and_changes_nothing() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    repo.insert_with_unique_slug(&new(30, "a", None, Some(""), ty), None)
        .await
        .unwrap();
    repo.insert_with_unique_slug(&new(31, "b", None, Some(""), ty), None)
        .await
        .unwrap();
    let err = repo
        .apply_tree(
            ty,
            &[
                TreeChange {
                    id: 30,
                    parent_id: None,
                    position: 99,
                    path: "taken".into(),
                },
                TreeChange {
                    id: 31,
                    parent_id: None,
                    position: 5,
                    path: "taken".into(),
                },
            ],
        )
        .await;
    assert!(matches!(err, Err(AppError::Conflict { .. })), "{err:?}");
    let a = repo.get(30).await.unwrap();
    assert_eq!(
        (a.path.as_deref(), a.position),
        (Some("a"), 0),
        "rolled back"
    );
}

#[tokio::test]
async fn lookups_by_path_rows_in_order_and_the_first_root() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    let mut p = new(40, "later", None, Some(""), ty);
    p.position = 20;
    repo.insert_with_unique_slug(&p, None).await.unwrap();
    let mut p = new(41, "first", None, Some(""), ty);
    p.position = 10;
    repo.insert_with_unique_slug(&p, None).await.unwrap();
    repo.insert_with_unique_slug(&new(42, "child", Some(41), Some("first/"), ty), None)
        .await
        .unwrap();
    assert_eq!(repo.get_by_path(ty, "first/child").await.unwrap().id, 42);
    assert!(repo.get_by_path(ty, "nope").await.is_err());
    assert_eq!(repo.first_root(ty).await.unwrap().map(|r| r.id), Some(41));
    sqlx::query("UPDATE posts SET status = 'trash' WHERE id = 42")
        .execute(db.pool())
        .await
        .unwrap();
    let rows = repo.tree_rows(ty).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [41, 40],
        "trash excluded, ordered by position"
    );
    assert!(
        repo.get_by_path(ty, "first/child").await.is_err(),
        "a trashed entry has no address"
    );
}

#[tokio::test]
async fn switching_a_type_to_hierarchical_backfills_flat_paths_and_back() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = PostType::register("late-guide").expect("register");
    repo.insert(&new(50, "one", None, None, ty)).await.unwrap();
    repo.insert(&new(51, "two", None, None, ty)).await.unwrap();
    assert_eq!(repo.backfill_paths(ty).await.unwrap(), 2);
    assert_eq!(repo.get(50).await.unwrap().path.as_deref(), Some("one"));
    assert_eq!(repo.clear_paths(ty).await.unwrap(), 2);
    assert_eq!(repo.get(51).await.unwrap().path, None);
}

#[tokio::test]
async fn published_tree_lists_published_unprotected_rows_in_preorder() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    repo.insert_with_unique_slug(&new(60, "b", None, Some(""), ty), None)
        .await
        .unwrap();
    let mut first = new(61, "a", None, Some(""), ty);
    first.position = -5;
    first.content = serde_json::json!({"schema_version": 1, "blocks": [{"type": "paragraph"}]});
    first.layout = Some(serde_json::json!({"rows": []}));
    first.excerpt = Some("an excerpt".into());
    first.meta = serde_json::json!({"seo": {"title": "x"}, "fields": {"order": 3}});
    repo.insert_with_unique_slug(&first, None).await.unwrap();
    repo.insert_with_unique_slug(&new(62, "a1", Some(61), Some("a/"), ty), None)
        .await
        .unwrap();
    let mut draft = new(63, "draft", Some(61), Some("a/"), ty);
    draft.status = PostStatus::Draft;
    repo.insert_with_unique_slug(&draft, None).await.unwrap();
    let mut locked = new(64, "locked", None, Some(""), ty);
    locked.password_hash = Some("x".into());
    repo.insert_with_unique_slug(&locked, None).await.unwrap();
    let rows = repo.published_tree(ty, 100).await.unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [61, 62, 60],
        "preorder; no draft, no protected row"
    );
    // Navigation rows: no blocks, layout or excerpt; of meta only fields.
    let a = &rows[0];
    assert_eq!(a.content, serde_json::json!({}));
    assert_eq!(a.layout, None);
    assert_eq!(a.excerpt, None);
    assert_eq!(a.meta, serde_json::json!({"fields": {"order": 3}}));
    assert_eq!((a.slug.as_str(), a.path.as_deref()), ("a", Some("a")));
    assert_eq!(rows[2].meta, serde_json::json!({}), "no fields, empty meta");
    let capped = repo.published_tree(ty, 2).await.unwrap();
    assert_eq!(capped.len(), 2);
}

#[tokio::test]
async fn depth_and_sibling_position_read_only_the_chain_and_the_siblings() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    for (id, slug, parent, prefix) in [
        (40, "root", None, ""),
        (41, "mid", Some(40), "root/"),
        (42, "leaf", Some(41), "root/mid/"),
        (43, "other", None, ""),
    ] {
        repo.insert_with_unique_slug(&new(id, slug, parent, Some(prefix), ty), None)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE posts SET position = id * 10 WHERE id IN (40, 41, 42, 43)")
        .execute(db.pool())
        .await
        .unwrap();

    assert_eq!(repo.tree_depth(ty, 40, 9).await.unwrap(), Some(1));
    assert_eq!(repo.tree_depth(ty, 42, 9).await.unwrap(), Some(3));
    assert_eq!(repo.tree_depth(ty, 42, 2).await.unwrap(), Some(2), "capped");
    assert_eq!(repo.tree_depth(ty, 999, 9).await.unwrap(), None, "missing");
    let other = PostType::register("guide-repo-other").expect("register");
    assert_eq!(repo.tree_depth(other, 42, 9).await.unwrap(), None, "type");

    assert_eq!(
        repo.max_sibling_position(ty, None).await.unwrap(),
        Some(430)
    );
    assert_eq!(
        repo.max_sibling_position(ty, Some(41)).await.unwrap(),
        Some(420)
    );
    assert_eq!(repo.max_sibling_position(ty, Some(42)).await.unwrap(), None);

    // A trashed entry is not a sibling, and its children become orphans
    // heading their own chain (depth 1), as `hierarchy::depth_of` counts.
    sqlx::query("UPDATE posts SET status = 'trash' WHERE id IN (41, 43)")
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(
        repo.max_sibling_position(ty, None).await.unwrap(),
        Some(400)
    );
    assert_eq!(repo.tree_depth(ty, 42, 9).await.unwrap(), Some(1));
    assert_eq!(repo.tree_depth(ty, 41, 9).await.unwrap(), None, "trashed");
}

#[tokio::test]
async fn a_loop_stops_at_the_depth_limit() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    repo.insert_with_unique_slug(&new(50, "p", None, Some(""), ty), None)
        .await
        .unwrap();
    repo.insert_with_unique_slug(&new(51, "q", Some(50), Some("p/"), ty), None)
        .await
        .unwrap();
    sqlx::query("UPDATE posts SET parent_id = 51 WHERE id = 50")
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(repo.tree_depth(ty, 50, 9).await.unwrap(), Some(9));
}

#[tokio::test]
async fn update_with_prior_checked_rejects_stale_tree_snapshot() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    repo.insert_with_unique_slug(&new(70, "docs", None, Some(""), ty), None)
        .await
        .unwrap();
    repo.insert_with_unique_slug(&new(71, "intro", Some(70), Some("docs/"), ty), None)
        .await
        .unwrap();

    // Capture expected snapshot before a concurrent tree edit adds a child.
    let expected: Vec<TreeSnapshot> = repo
        .tree_rows(ty)
        .await
        .unwrap()
        .into_iter()
        .map(|r| TreeSnapshot {
            id: r.id,
            parent_id: r.parent_id,
            position: r.position,
            slug: r.slug,
            path: r.path,
        })
        .collect();

    repo.insert_with_unique_slug(&new(72, "late-child", Some(70), Some("docs/"), ty), None)
        .await
        .unwrap();

    let outcome = repo
        .update_with_prior_checked(
            &PostUpdate {
                id: 70,
                status: None,
                slug: Some("guides".to_owned()),
                title: None,
                content: None,
                excerpt: None,
                parent_id: None,
                position: None,
                meta: None,
                fields: None,
                scheduled_for: None,
                clear_schedule: false,
                password_hash: None,
                term_ids: None,
                expect_status: Some(PostStatus::Published),
                touch_updated_at: false,
                layout: None,
            },
            ty,
            &expected,
            &[
                TreeChange {
                    id: 70,
                    parent_id: None,
                    position: 0,
                    path: "guides".to_owned(),
                },
                TreeChange {
                    id: 71,
                    parent_id: Some(70),
                    position: 0,
                    path: "guides/intro".to_owned(),
                },
            ],
            None,
        )
        .await
        .unwrap();

    assert!(
        outcome.is_none(),
        "stale expected snapshot must return None without writing"
    );
    assert_eq!(repo.get(70).await.unwrap().path.as_deref(), Some("docs"));
    assert_eq!(
        repo.get(72).await.unwrap().path.as_deref(),
        Some("docs/late-child")
    );
}

#[tokio::test]
async fn concurrent_rename_and_move_do_not_deadlock() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    repo.insert_with_unique_slug(&new(80, "a", None, Some(""), ty), None)
        .await
        .unwrap();
    repo.insert_with_unique_slug(&new(81, "b", None, Some(""), ty), None)
        .await
        .unwrap();

    let expected: Vec<TreeSnapshot> = repo
        .tree_rows(ty)
        .await
        .unwrap()
        .into_iter()
        .map(|r| TreeSnapshot {
            id: r.id,
            parent_id: r.parent_id,
            position: r.position,
            slug: r.slug,
            path: r.path,
        })
        .collect();

    let r1 = repo.clone();
    let e1 = expected.clone();
    let rename_task = tokio::spawn(async move {
        r1.update_with_prior_checked(
            &PostUpdate {
                id: 81,
                status: None,
                slug: Some("b-renamed".to_owned()),
                title: None,
                content: None,
                excerpt: None,
                parent_id: None,
                position: None,
                meta: None,
                fields: None,
                scheduled_for: None,
                clear_schedule: false,
                password_hash: None,
                term_ids: None,
                expect_status: Some(PostStatus::Published),
                touch_updated_at: false,
                layout: None,
            },
            ty,
            &e1,
            &[TreeChange {
                id: 81,
                parent_id: None,
                position: 0,
                path: "b-renamed".to_owned(),
            }],
            None,
        )
        .await
    });

    let r2 = repo.clone();
    let move_task = tokio::spawn(async move {
        r2.apply_tree_checked(
            ty,
            &expected,
            &[TreeChange {
                id: 80,
                parent_id: None,
                position: 5,
                path: "a".to_owned(),
            }],
        )
        .await
    });

    let (res1, res2) = tokio::join!(rename_task, move_task);
    let r1_ok = res1.unwrap().expect("rename must not deadlock");
    let r2_ok = res2.unwrap().expect("move must not deadlock");
    assert!(
        r1_ok.is_some() || r2_ok.is_some(),
        "at least one concurrent operation must commit cleanly"
    );
}

#[tokio::test]
async fn insert_with_unique_slug_re_reads_renamed_parent_under_tree_lock() {
    let db = TestDb::new().await;
    seed_author(db.pool()).await;
    let repo = PostsRepo::new(db.pool().clone());
    let ty = guide();
    repo.insert_with_unique_slug(&new(90, "guides", None, Some(""), ty), None)
        .await
        .unwrap();

    // Parent is renamed from `guides` -> `docs` before child insert completes,
    // even though the child NewPost carries the pre-rename `guides/` prefix.
    let expected: Vec<TreeSnapshot> = repo
        .tree_rows(ty)
        .await
        .unwrap()
        .into_iter()
        .map(|r| TreeSnapshot {
            id: r.id,
            parent_id: r.parent_id,
            position: r.position,
            slug: r.slug,
            path: r.path,
        })
        .collect();
    repo.apply_tree_checked(
        ty,
        &expected,
        &[TreeChange {
            id: 90,
            parent_id: None,
            position: 0,
            path: "docs".to_owned(),
        }],
    )
    .await
    .unwrap()
    .expect("parent rename");

    let child = repo
        .insert_with_unique_slug(&new(91, "intro", Some(90), Some("guides/"), ty), None)
        .await
        .unwrap();
    assert_eq!(child.path.as_deref(), Some("docs/intro"));
}
