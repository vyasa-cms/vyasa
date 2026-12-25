//! The two reads a weekly traffic note is judged from: complete days only,
//! and only the referrers that sent enough in the last week.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{Days, NaiveDate};
use vyasa_db::repo::AudienceRepo;
use vyasa_testkit::TestDb;

async fn views(db: &TestDb, ago: i32, path: &str, referrer: &str, views: i64) {
    sqlx::query(
        "INSERT INTO page_views (day, path, referrer, views)
         VALUES (CURRENT_DATE - $1::INT, $2, $3, $4)",
    )
    .bind(ago)
    .bind(path)
    .bind(referrer)
    .bind(views)
    .execute(db.pool())
    .await
    .expect("seed a view row");
}

fn before(today: NaiveDate, days: u64) -> NaiveDate {
    today - Days::new(days)
}

#[tokio::test]
async fn the_reads_cover_the_complete_days_of_the_window() {
    let db = TestDb::new().await;
    let repo = AudienceRepo::new(db.pool().clone());
    let empty = repo.view_window().await.unwrap();
    assert_eq!(empty.oldest, None);
    let today = empty.today;

    views(&db, 0, "/a/", "", 100).await;
    views(&db, 1, "/a/", "", 2).await;
    views(&db, 1, "/a/", "busy.example", 20).await;
    views(&db, 7, "/b/", "quiet.example", 19).await;
    views(&db, 8, "/b/", "quiet.example", 500).await;
    views(&db, 56, "/a/", "busy.example", 3).await;
    views(&db, 57, "/a/", "busy.example", 9).await;

    assert_eq!(
        repo.view_window().await.unwrap().oldest,
        Some(before(today, 57))
    );
    assert_eq!(
        repo.daily_path_views(today, 56).await.unwrap(),
        [
            (before(today, 56), "/a/".to_owned(), 3),
            (before(today, 8), "/b/".to_owned(), 500),
            (before(today, 7), "/b/".to_owned(), 19),
            (before(today, 1), "/a/".to_owned(), 22),
        ]
    );
    assert_eq!(
        repo.daily_referrer_views(today, 56, 20).await.unwrap(),
        [
            (before(today, 56), "busy.example".to_owned(), 3),
            (before(today, 1), "busy.example".to_owned(), 20),
        ]
    );
}
