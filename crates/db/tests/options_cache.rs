//! The options read cache: inside a request, a write by anyone (this
//! repo, raw SQL standing in for another instance) is seen by the next
//! request, and a write through the repo at once; outside a request every
//! read goes to the database. One test in its own binary, since the cache
//! generation is process-wide.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::json;
use vyasa_db::repo::options::request_scope;
use vyasa_db::repo::OptionsRepo;
use vyasa_testkit::TestDb;

#[tokio::test]
async fn option_reads_are_cached_until_anyone_writes_one() {
    let db = TestDb::new().await;
    let repo = OptionsRepo::new(db.pool().clone());
    let reader = repo.clone();
    let pool = db.pool().clone();
    repo.set("site_title", &json!("First")).await.unwrap();

    // Behind the repo's back, as another instance writes: a request that
    // already read the options keeps its view...
    request_scope(async {
        assert_eq!(reader.get("site_title").await.unwrap(), json!("First"));
        sqlx::query("UPDATE options SET value = '\"Second\"' WHERE key = 'site_title'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(reader.get("site_title").await.unwrap(), json!("First"));
    })
    .await;
    // ...and the next one sees the write, missing keys included.
    request_scope(async {
        assert_eq!(reader.get("site_title").await.unwrap(), json!("Second"));
        assert!(reader.get("no_such_key").await.is_err());
    })
    .await;
    sqlx::query("INSERT INTO options (key, value) VALUES ('no_such_key', '1')")
        .execute(&pool)
        .await
        .unwrap();
    request_scope(async {
        assert_eq!(reader.get("no_such_key").await.unwrap(), json!(1));
    })
    .await;
    sqlx::query("DELETE FROM options WHERE key = 'no_such_key'")
        .execute(&pool)
        .await
        .unwrap();
    request_scope(async {
        assert!(
            reader.get("no_such_key").await.is_err(),
            "a delete is a write"
        );
    })
    .await;

    // A write through the repo is seen in the same request, by every clone.
    request_scope(async {
        assert_eq!(reader.get("site_title").await.unwrap(), json!("Second"));
        repo.set("site_title", &json!("Third")).await.unwrap();
        assert_eq!(reader.get("site_title").await.unwrap(), json!("Third"));
        repo.set_with_redirects("site_title", &json!("Fourth"), &[])
            .await
            .unwrap();
        assert_eq!(reader.get("site_title").await.unwrap(), json!("Fourth"));
    })
    .await;

    // Outside a request nothing is cached.
    assert_eq!(reader.get("site_title").await.unwrap(), json!("Fourth"));
    sqlx::query("UPDATE options SET value = '\"Fifth\"' WHERE key = 'site_title'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(reader.get("site_title").await.unwrap(), json!("Fifth"));
    assert_eq!(
        reader.get_fresh("site_title").await.unwrap(),
        json!("Fifth")
    );
}
