//! An imported entry and the source it was converted from are saved together.
#![allow(clippy::expect_used)]

use vyasa_db::content_models::{PostStatus, PostType};
use vyasa_db::models::Role;
use vyasa_db::repo::{ImportedSourcesRepo, NewPost, NewUser, PostsRepo, UsersRepo};
use vyasa_testkit::TestDb;

fn entry(author_id: i64) -> NewPost {
    NewPost {
        id: vyasa_common::next_id_i64(),
        layout: None,
        post_type: PostType::Post,
        status: PostStatus::Draft,
        slug: "old".to_owned(),
        title: "Old".to_owned(),
        content: serde_json::json!({"schema_version": 1, "blocks": []}),
        excerpt: None,
        author_id,
        parent_id: None,
        meta: serde_json::json!({}),
        published_at: None,
        scheduled_for: None,
        password_hash: None,
        position: 0,
        path_prefix: None,
    }
}

#[tokio::test]
async fn an_entry_whose_source_cannot_be_kept_is_not_saved_either() {
    let db = TestDb::new().await;
    let author = vyasa_common::next_id_i64();
    UsersRepo::new(db.pool().clone())
        .insert(&NewUser {
            id: author,
            email: "ada@example.com",
            username: "ada",
            display_name: "Ada",
            password_hash: None,
            role: Role::Admin,
            bio: "",
        })
        .await
        .expect("user");
    let posts = PostsRepo::new(db.pool().clone());
    let sources = ImportedSourcesRepo::new(db.pool().clone());

    let kept = entry(author);
    posts
        .insert_imported(
            &kept,
            "<p>old</p>",
            &["one".to_owned()],
            &["https://old.example/?p=1".to_owned()],
        )
        .await
        .expect("insert");
    let row = sources.get(kept.id).await.expect("get").expect("kept");
    assert_eq!(row.html, "<p>old</p>");
    assert_eq!(
        sources.addresses_of(kept.id).await.expect("addresses"),
        ["https://old.example/?p=1"]
    );

    // Postgres takes no NUL in text, so the source insert fails.
    let mut lost = entry(author);
    lost.slug = "lost".to_owned();
    assert!(posts
        .insert_imported(&lost, "a\0b", &[], &[])
        .await
        .is_err());
    assert!(posts.get(lost.id).await.is_err(), "rolled back with it");

    // Nor one whose old addresses cannot be kept.
    let mut lost = entry(author);
    lost.slug = "lost-too".to_owned();
    let bad = ["a\0b".to_owned()];
    assert!(posts
        .insert_imported(&lost, "<p>old</p>", &[], &bad)
        .await
        .is_err());
    assert!(posts.get(lost.id).await.is_err(), "rolled back with it");
}
