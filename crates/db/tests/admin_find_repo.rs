//! What a person finds when they ask for a change in plain words: never more
//! than they may see, with a total that counts the rows left out.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use chrono::{DateTime, TimeZone, Utc};
use vyasa_db::content_models::{PostStatus, PostType};
use vyasa_db::repo::{
    AdminFindRepo, CommentFilter, EntryFilter, Eye, Hits, NewPost, PostsRepo, TermHit,
};
use vyasa_testkit::TestDb;

const ALL: Eye = Eye {
    all: true,
    own: None,
};
/// Ravi writes and sees only their own drafts.
const RAVI: Eye = Eye {
    all: false,
    own: Some(2),
};
const VISITOR: Eye = Eye {
    all: false,
    own: None,
};

const BY_ASHA: i64 = 10;
const DRAFT_BY_ASHA: i64 = 11;
const DRAFT_BY_RAVI: i64 = 12;
const LOCKED: i64 = 13;
const SCHEDULED: i64 = 14;
const TRASHED: i64 = 15;
const BLOCK: i64 = 16;

const NEWS: i64 = 20;
const EVENTS: i64 = 21;
const URGENT: i64 = 22;

fn day(d: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, d, 9, 0, 0).unwrap()
}

async fn sql(db: &TestDb, statement: &'static str) {
    sqlx::query(statement)
        .execute(db.pool())
        .await
        .expect(statement);
}

/// A site with one entry of each kind that is seen or found differently.
async fn site() -> (TestDb, AdminFindRepo) {
    let db = TestDb::new().await;
    sql(
        &db,
        "INSERT INTO users (id, email, username, display_name, password_hash, role)
         VALUES (1, 'asha@example.com', 'asha', 'Asha Rao', 'x', 'editor'),
                (2, 'ravi@example.com', 'ravi', 'Ravi Sen', 'x', 'author')",
    )
    .await;
    let posts = PostsRepo::new(db.pool().clone());
    for (id, author_id, status, title) in [
        (BY_ASHA, 1, PostStatus::Published, "Sports day results"),
        (DRAFT_BY_ASHA, 1, PostStatus::Draft, "Exam results"),
        (DRAFT_BY_RAVI, 2, PostStatus::Draft, "100% attendance"),
        (LOCKED, 1, PostStatus::Published, "Staff results"),
        (SCHEDULED, 1, PostStatus::Scheduled, "Open_day"),
        (TRASHED, 1, PostStatus::Trash, "Old results"),
        (BLOCK, 1, PostStatus::Published, "Results block"),
    ] {
        posts
            .insert(&NewPost {
                id,
                post_type: PostType::Post,
                status,
                slug: format!("p{id}"),
                title: title.to_owned(),
                content: serde_json::json!({"schema_version": 1, "blocks": []}),
                excerpt: None,
                author_id,
                parent_id: None,
                meta: serde_json::json!({}),
                published_at: (status == PostStatus::Published).then(|| day(10)),
                scheduled_for: (status == PostStatus::Scheduled).then(|| day(20)),
                password_hash: (id == LOCKED).then(|| "x".to_owned()),
                layout: None,
                position: 0,
                path_prefix: None,
            })
            .await
            .expect("post");
    }
    sql(&db, "UPDATE posts SET type = 'block' WHERE id = 16").await;
    sql(&db, "UPDATE posts SET sticky = true WHERE id = 10").await;
    // A draft goes by the day it was made.
    sql(
        &db,
        "UPDATE posts SET created_at = '2026-11-05T09:00:00Z' WHERE id IN (11, 12, 15)",
    )
    .await;
    sql(
        &db,
        "INSERT INTO terms (id, taxonomy, name, slug)
         VALUES (20, 'category', 'News', 'news'), (21, 'category', 'Events', 'events'),
                (22, 'tag', 'Urgent news', 'urgent')",
    )
    .await;
    sql(
        &db,
        "INSERT INTO term_relationships (post_id, term_id)
         VALUES (10, 20), (11, 20), (12, 20), (15, 20), (14, 22)",
    )
    .await;
    sql(
        &db,
        "INSERT INTO comments
             (id, post_id, author_name, author_email, content, status, created_at)
         VALUES (30, 10, 'Meera', 'meera@example.com', 'Well done!', 'pending',
                 '2026-11-11T09:00:00Z'),
                (31, 11, 'Bot 9', 'bot@example.com', 'Buy 100% real', 'spam',
                 '2026-11-12T09:00:00Z'),
                (32, 10, 'Meera', 'meera@example.com', 'Which day?', 'approved',
                 '2026-11-13T09:00:00Z')",
    )
    .await;
    let find = AdminFindRepo::new(db.pool().clone());
    (db, find)
}

async fn entries(find: &AdminFindRepo, eye: Eye, filter: EntryFilter) -> Vec<i64> {
    let found = find.entries(eye, &filter, 0, 50).await.expect("entries");
    let mut ids: Vec<i64> = found.rows.iter().map(|row| row.id).collect();
    assert_eq!(found.total, i64::try_from(ids.len()).unwrap());
    ids.sort_unstable();
    ids
}

async fn comments(find: &AdminFindRepo, filter: CommentFilter) -> Vec<i64> {
    let found = find.comments(ALL, &filter, 0, 50).await.expect("comments");
    let ids: Vec<i64> = found.rows.iter().map(|row| row.id).collect();
    assert_eq!(found.total, i64::try_from(ids.len()).unwrap());
    ids
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|w| (*w).to_owned()).collect()
}

#[tokio::test]
async fn a_person_finds_only_the_entries_they_see() {
    let (_db, find) = site().await;
    let any = EntryFilter::default;
    assert_eq!(
        entries(&find, ALL, any()).await,
        [BY_ASHA, DRAFT_BY_ASHA, DRAFT_BY_RAVI, LOCKED, SCHEDULED]
    );
    // Not Asha's draft, nor the entry behind a password.
    assert_eq!(entries(&find, RAVI, any()).await, [BY_ASHA, DRAFT_BY_RAVI]);
    assert_eq!(entries(&find, VISITOR, any()).await, [BY_ASHA]);
    // Asking for a status does not widen what is seen.
    let drafts = EntryFilter {
        status: Some("draft"),
        ..any()
    };
    assert_eq!(entries(&find, RAVI, drafts).await, [DRAFT_BY_RAVI]);
}

#[tokio::test]
async fn the_trash_is_listed_only_when_asked_for() {
    let (_db, find) = site().await;
    let results = EntryFilter {
        words: words(&["RESULTS"]),
        ..EntryFilter::default()
    };
    assert_eq!(
        entries(&find, ALL, results.clone()).await,
        [BY_ASHA, DRAFT_BY_ASHA, LOCKED]
    );
    let trash = EntryFilter {
        status: Some("trash"),
        ..results
    };
    assert_eq!(entries(&find, ALL, trash.clone()).await, [TRASHED]);
    assert!(entries(&find, RAVI, trash).await.is_empty());
}

#[tokio::test]
async fn words_are_taken_as_written_and_must_all_be_there() {
    let (_db, find) = site().await;
    let titled = |list: &[&str]| EntryFilter {
        words: words(list),
        ..EntryFilter::default()
    };
    assert_eq!(
        entries(&find, ALL, titled(&["day", "results"])).await,
        [BY_ASHA]
    );
    // As patterns, these two would fit every title.
    assert_eq!(entries(&find, ALL, titled(&["%"])).await, [DRAFT_BY_RAVI]);
    assert_eq!(entries(&find, ALL, titled(&["_"])).await, [SCHEDULED]);
}

#[tokio::test]
async fn entries_are_found_by_term_author_pin_and_type() {
    let (_db, find) = site().await;
    let any = EntryFilter::default;
    let in_news = EntryFilter {
        term: Some(NEWS),
        ..any()
    };
    assert_eq!(
        entries(&find, ALL, in_news).await,
        [BY_ASHA, DRAFT_BY_ASHA, DRAFT_BY_RAVI]
    );
    // The scheduled entry has a tag, which is no category.
    let uncategorised = EntryFilter {
        without: Some("category"),
        ..any()
    };
    assert_eq!(
        entries(&find, ALL, uncategorised).await,
        [LOCKED, SCHEDULED]
    );
    let by_ravi = EntryFilter {
        author: Some("ravi".into()),
        ..any()
    };
    assert_eq!(entries(&find, ALL, by_ravi).await, [DRAFT_BY_RAVI]);
    let pinned = EntryFilter {
        pinned: Some(true),
        ..any()
    };
    assert_eq!(entries(&find, ALL, pinned).await, [BY_ASHA]);
    let pages = EntryFilter {
        kind: Some("page".into()),
        ..any()
    };
    assert!(entries(&find, ALL, pages).await.is_empty());
}

#[tokio::test]
async fn a_period_has_its_first_moment_and_not_its_last() {
    let (_db, find) = site().await;
    let between = |from, until| EntryFilter {
        from: Some(from),
        until: Some(until),
        ..EntryFilter::default()
    };
    assert_eq!(
        entries(&find, ALL, between(day(10), day(20))).await,
        [BY_ASHA, LOCKED]
    );
    assert_eq!(
        entries(&find, ALL, between(day(20), day(21))).await,
        [SCHEDULED]
    );
    assert_eq!(
        entries(&find, ALL, between(day(5), day(10))).await,
        [DRAFT_BY_ASHA, DRAFT_BY_RAVI]
    );
}

#[tokio::test]
async fn a_cut_list_gives_the_total_and_goes_on_where_it_stopped() {
    let (_db, find) = site().await;
    let any = EntryFilter::default();
    let first = find.entries(ALL, &any, 0, 2).await.unwrap();
    assert_eq!(first.total, 5);
    // Newest first: the scheduled one, then the later id of the 10th.
    let ids = |hits: &Hits<_>| hits.rows.iter().map(entry_id).collect::<Vec<_>>();
    assert_eq!(ids(&first), [SCHEDULED, LOCKED]);
    let next = find.entries(ALL, &any, 2, 50).await.unwrap();
    assert_eq!(next.total, 5);
    assert_eq!(ids(&next), [BY_ASHA, DRAFT_BY_RAVI, DRAFT_BY_ASHA]);
}

fn entry_id(row: &vyasa_db::repo::EntryHit) -> i64 {
    row.id
}

#[tokio::test]
async fn a_term_counts_only_the_entries_the_person_sees() {
    let (_db, find) = site().await;
    let posts = |hits: Hits<TermHit>, id| {
        let row = hits.rows.into_iter().find(|row| row.id == id);
        row.expect("term").posts
    };
    // Three outside the trash; Ravi does not learn of Asha's draft.
    let all = find.terms(ALL, &[], None, 0, 50).await.unwrap();
    assert_eq!(all.total, 3);
    assert_eq!(posts(all, NEWS), 3);
    let ravi = find.terms(RAVI, &[], None, 0, 50).await.unwrap();
    assert_eq!(posts(ravi, NEWS), 2);

    let named = find.terms(ALL, &words(&["news"]), None, 0, 50).await;
    let named: Vec<i64> = named.unwrap().rows.iter().map(|row| row.id).collect();
    assert_eq!(named, [NEWS, URGENT]);
    let categories = find.terms(ALL, &[], Some("category"), 0, 1).await.unwrap();
    assert_eq!(categories.total, 2);
    assert_eq!(categories.rows[0].id, EVENTS);
}

#[tokio::test]
async fn comments_are_found_newest_first_by_what_was_asked() {
    let (_db, find) = site().await;
    let any = CommentFilter::default;
    assert_eq!(comments(&find, any()).await, [32, 31, 30]);
    let spam = CommentFilter {
        status: Some("spam"),
        ..any()
    };
    assert_eq!(comments(&find, spam).await, [31]);
    let by_meera = CommentFilter {
        author: Some("MEERA".into()),
        post: Some(BY_ASHA),
        ..any()
    };
    assert_eq!(comments(&find, by_meera).await, [32, 30]);
    let percent = CommentFilter {
        words: words(&["%"]),
        ..any()
    };
    assert_eq!(comments(&find, percent).await, [31]);
    let period = CommentFilter {
        from: Some(day(11)),
        until: Some(day(13)),
        ..any()
    };
    assert_eq!(comments(&find, period).await, [31, 30]);
}

#[tokio::test]
async fn a_comment_does_not_give_away_the_title_of_a_hidden_entry() {
    let (_db, find) = site().await;
    let title = |hits: Hits<vyasa_db::repo::CommentHit>, id| {
        let row = hits.rows.into_iter().find(|row| row.id == id);
        row.expect("comment").post
    };
    let any = CommentFilter::default();
    let ravi = find.comments(RAVI, &any, 0, 50).await.unwrap();
    assert_eq!(title(ravi.clone(), 31), None);
    assert_eq!(title(ravi, 30).as_deref(), Some("Sports day results"));
    let all = find.comments(ALL, &any, 0, 50).await.unwrap();
    assert_eq!(title(all, 31).as_deref(), Some("Exam results"));
}
