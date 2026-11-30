//! The options read cache: a repo write is seen at once, a write behind
//! the repo's back only after an invalidation (or the TTL). One test in
//! its own binary, since the cache generation is process-wide.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::json;
use vyasa_db::repo::options::invalidate_cache;
use vyasa_db::repo::OptionsRepo;
use vyasa_testkit::TestDb;

#[tokio::test]
async fn option_reads_are_cached_until_a_write_or_an_invalidation() {
    let db = TestDb::new().await;
    let repo = OptionsRepo::new(db.pool().clone());
    let reader = repo.clone();

    repo.set("site_title", &json!("First")).await.unwrap();
    assert_eq!(reader.get("site_title").await.unwrap(), json!("First"));

    // A repo write is seen by every clone at once.
    repo.set("site_title", &json!("Second")).await.unwrap();
    assert_eq!(reader.get("site_title").await.unwrap(), json!("Second"));

    // Behind the repo's back: the cached read stands...
    sqlx::query("UPDATE options SET value = '\"Third\"' WHERE key = 'site_title'")
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(reader.get("site_title").await.unwrap(), json!("Second"));
    // ...until the cache is invalidated (an option event from another
    // instance does this).
    invalidate_cache();
    assert_eq!(reader.get("site_title").await.unwrap(), json!("Third"));

    // A missing key is cached as missing, and a write makes it appear.
    assert!(reader.get("no_such_key").await.is_err());
    repo.set("no_such_key", &json!(1)).await.unwrap();
    assert_eq!(reader.get("no_such_key").await.unwrap(), json!(1));

    // `set_with_redirects` invalidates too.
    repo.set_with_redirects("site_title", &json!("Fourth"), &[])
        .await
        .unwrap();
    assert_eq!(reader.get("site_title").await.unwrap(), json!("Fourth"));
}
