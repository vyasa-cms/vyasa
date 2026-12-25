//! The stored weekly traffic notes: one a week, one running at a time.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{Days, NaiveDate};
use serde_json::json;
use vyasa_db::repo::InsightNotesRepo;
use vyasa_testkit::TestDb;

fn week(n: u64) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + Days::new(7 * n)
}

#[tokio::test]
async fn one_note_a_week_and_one_run_at_a_time() {
    let db = TestDb::new().await;
    let repo = InsightNotesRepo::new(db.pool().clone());
    let first = repo.start(week(1)).await.unwrap().expect("starts");
    assert_eq!(first.status, "running");
    assert!(first.findings.is_none());
    // Neither the same week nor another one starts while it runs.
    assert!(repo.start(week(1)).await.unwrap().is_none());
    assert!(repo.start(week(2)).await.unwrap().is_none());

    assert!(repo
        .finish(first.id, &json!({"n": 1}), Some("words"), None)
        .await
        .unwrap());
    // Run again for the same week: the week's one note, written anew under
    // a new id, so the replaced run cannot read or end it.
    let again = repo.start(week(1)).await.unwrap().expect("starts again");
    assert_ne!(again.id, first.id);
    assert!(again.findings.is_none());
    assert!(repo.get(first.id).await.unwrap().is_none());
    assert!(!repo.finish(first.id, &json!({}), None, None).await.unwrap());
    assert!(!repo.fail(first.id, "late").await.unwrap());
    assert!(repo.fail(again.id, "it broke").await.unwrap());
    // What has ended cannot end a second time.
    assert!(!repo.finish(again.id, &json!({}), None, None).await.unwrap());

    let stored = repo.get(again.id).await.unwrap().expect("kept");
    assert_eq!(
        (stored.status.as_str(), stored.not_done.as_deref()),
        ("failed", Some("it broke"))
    );
    assert_eq!(repo.list().await.unwrap().len(), 1);
    assert_eq!(repo.newest_week_end().await.unwrap(), Some(week(1)));
}

#[tokio::test]
async fn only_the_last_26_notes_are_kept() {
    let db = TestDb::new().await;
    let repo = InsightNotesRepo::new(db.pool().clone());
    for n in 0..28 {
        let note = repo.start(week(n)).await.unwrap().expect("starts");
        assert!(repo.finish(note.id, &json!({}), None, None).await.unwrap());
    }
    let kept = repo.list().await.unwrap();
    assert_eq!(kept.len(), 26);
    assert_eq!((kept[0].week_end, kept[25].week_end), (week(27), week(2)));
}

#[tokio::test]
async fn a_run_nobody_finishes_is_marked_failed() {
    let db = TestDb::new().await;
    let repo = InsightNotesRepo::new(db.pool().clone());
    let note = repo.start(week(1)).await.unwrap().expect("starts");
    assert_eq!(repo.end_abandoned().await.unwrap(), 0);
    sqlx::query("UPDATE insight_notes SET created_at = now() - interval '1 hour'")
        .execute(db.pool())
        .await
        .expect("age the run");
    assert_eq!(repo.end_abandoned().await.unwrap(), 1);
    let stored = repo.get(note.id).await.unwrap().expect("kept");
    assert_eq!(stored.status, "failed");
    // A restart cuts off a run however young it is.
    let young = repo.start(week(2)).await.unwrap().expect("starts");
    assert_eq!(repo.end_interrupted().await.unwrap(), 1);
    let stored = repo.get(young.id).await.unwrap().expect("kept");
    assert_eq!(stored.status, "failed");
}
