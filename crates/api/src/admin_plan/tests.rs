//! Plans against real rows: who may do what, what the loader tells the rules,
//! and that a check writes nothing. The rules themselves are tested in
//! `vyasa_core::admin_plan`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#![allow(missing_docs)]

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use serde_json::json;
use vyasa_core::admin_plan::{Action, Checked, Kind, Line, Plan, Refusal, RefusalKind, TermRef};
use vyasa_core::content::fields::{ContentFieldsService, FieldKind, NewField};
use vyasa_core::post::CreatePost;
use vyasa_core::BlockDocument;
use vyasa_db::content_models::{CommentStatus, PostStatus, PostType, Taxonomy};
use vyasa_db::models::Role;
use vyasa_db::repo::{
    ApiKeysRepo, CommentsRepo, ManagedRepo, NewComment, NewTerm, NewUser, OptionsRepo, PluginsRepo,
    PostsRepo, SessionsRepo, TermsRepo, UsersRepo,
};
use vyasa_testkit::TestDb;

use super::check;
use crate::authz::tests::{test_state, TestState};
use crate::middleware::api_key::ApiKeyPrincipal;
use crate::middleware::auth::CurrentUser;
use crate::middleware::Principal;

mod run;

const EDITOR: i64 = 97_501;
const AUTHOR: i64 = 97_502;
const CONTRIBUTOR: i64 = 97_503;
const SOMEONE_ELSE: i64 = 97_504;

const NEWS: i64 = 97_510;
const EVENTS: i64 = 97_511;
const COMMENT: i64 = 97_520;

/// One person's entries, one for each state an action starts from.
struct Entries {
    draft: i64,
    /// Published and filed under NEWS.
    published: i64,
    pinned: i64,
    trashed: i64,
}

async fn seeded(db: &TestDb) -> TestState {
    let users = UsersRepo::new(db.pool().clone());
    for (id, name, role) in [
        (EDITOR, "editor", Role::Editor),
        (AUTHOR, "author", Role::Author),
        (CONTRIBUTOR, "contributor", Role::Contributor),
        (SOMEONE_ELSE, "someone", Role::Author),
    ] {
        users
            .insert(&NewUser {
                id,
                email: &format!("{name}-plan@example.com"),
                username: &format!("{name}plan"),
                display_name: name,
                password_hash: None,
                role,
                bio: "",
            })
            .await
            .unwrap();
    }
    let terms = TermsRepo::new(db.pool().clone());
    for (id, name, slug) in [(NEWS, "News", "news"), (EVENTS, "Events", "events")] {
        terms
            .insert(&NewTerm {
                id,
                taxonomy: Taxonomy::Category,
                name,
                slug,
                parent_id: None,
                meta: json!({}),
            })
            .await
            .unwrap();
    }
    test_state(db)
}

async fn post(state: &TestState, author: i64, slug: &str, status: PostStatus) -> i64 {
    let scheduled_for = (status == PostStatus::Scheduled).then(|| Utc::now() + Duration::days(3));
    let row = state
        .posts
        .create(CreatePost {
            post_type: PostType::Post,
            status,
            title: format!("The {slug} entry"),
            slug: Some(slug.to_owned()),
            content: BlockDocument::new(Vec::new()),
            excerpt: None,
            author_id: author,
            parent_id: None,
            scheduled_for,
            password: None,
            term_ids: Some(vec![NEWS]),
            layout: None,
            position: None,
        })
        .await
        .unwrap();
    assert_eq!((row.status, row.slug.as_str()), (status, slug));
    row.id
}

async fn entries(state: &TestState, author: i64) -> Entries {
    let slug = |name: &str| format!("{name}-{author}");
    let draft = post(state, author, &slug("draft"), PostStatus::Draft).await;
    let published = post(state, author, &slug("published"), PostStatus::Published).await;
    let pinned = post(state, author, &slug("pinned"), PostStatus::Published).await;
    PostsRepo::new(state.pool.clone())
        .set_sticky(pinned, true)
        .await
        .unwrap();
    let trashed = post(state, author, &slug("trashed"), PostStatus::Draft).await;
    state.posts.trash(trashed).await.unwrap();
    Entries {
        draft,
        published,
        pinned,
        trashed,
    }
}

async fn comment(state: &TestState, on: i64) {
    CommentsRepo::new(state.pool.clone())
        .insert(&NewComment {
            id: COMMENT,
            post_id: on,
            author_user_id: None,
            author_name: "Reader",
            author_email: "reader@example.com",
            content: "Is the shop open on Sunday?",
            parent_id: None,
            status: CommentStatus::Pending,
        })
        .await
        .unwrap();
}

async fn person(state: &TestState, id: i64) -> Principal {
    let user = UsersRepo::new(state.pool.clone()).get(id).await.unwrap();
    // A real session: a run reads it again before every change.
    let sessions = SessionsRepo::new(state.pool.clone());
    let token = format!("tok-{id}");
    if sessions.get_live(&token).await.is_err() {
        sessions
            .insert(&token, id, Duration::hours(1), None, None)
            .await
            .unwrap();
    }
    Principal::Session(CurrentUser { token, user })
}

fn next_week() -> NaiveDateTime {
    (Utc::now() + Duration::days(7)).naive_utc()
}

/// The actions on entries that need no more than the right to edit them.
fn editing(on: &Entries) -> Vec<Action> {
    vec![
        Action::Draft {
            posts: vec![on.published],
        },
        Action::Trash {
            posts: vec![on.draft],
        },
        Action::Restore {
            posts: vec![on.trashed],
        },
        Action::Pin {
            posts: vec![on.published],
        },
        Action::Unpin {
            posts: vec![on.pinned],
        },
        Action::AddTerms {
            posts: vec![on.draft],
            terms: vec![TermRef::Id(EVENTS)],
        },
        Action::RemoveTerms {
            posts: vec![on.draft],
            terms: vec![TermRef::Id(NEWS)],
        },
    ]
}

/// The actions on entries that also need the right to make them public.
fn making_public(on: &Entries) -> Vec<Action> {
    vec![
        Action::Publish {
            posts: vec![on.draft],
        },
        Action::Schedule {
            posts: vec![on.draft],
            at: next_week(),
        },
    ]
}

fn on_terms_and_comments() -> Vec<Action> {
    let comments = vec![COMMENT];
    vec![
        Action::CreateTerm {
            name: "Recipes".to_owned(),
            kind: Kind::Tag,
        },
        Action::RenameTerm {
            term: TermRef::Id(NEWS),
            name: "Latest".to_owned(),
        },
        Action::MergeTerms {
            term: TermRef::Id(NEWS),
            into: TermRef::Id(EVENTS),
        },
        Action::Approve {
            comments: comments.clone(),
        },
        Action::Spam {
            comments: comments.clone(),
        },
        Action::TrashComment { comments },
    ]
}

async fn checked(state: &TestState, who: &Principal, steps: &[Action]) -> Result<Checked, Refusal> {
    match check(state, who, steps).await {
        Ok(result) => result,
        Err(error) => panic!("the check could not read the site: {:?}", error.0),
    }
}

async fn plan(state: &TestState, who: &Principal, steps: &[Action]) -> Plan {
    match checked(state, who, steps).await {
        Ok(Checked::Plan(plan)) => plan,
        other => panic!("{steps:?} gave {other:?}"),
    }
}

async fn refusal(state: &TestState, who: &Principal, steps: &[Action]) -> Refusal {
    match checked(state, who, steps).await {
        Err(refusal) => refusal,
        other => panic!("{steps:?} gave {other:?}"),
    }
}

async fn only_line(state: &TestState, who: &Principal, step: Action) -> Line {
    let mut plan = plan(state, who, &[step]).await;
    assert_eq!(plan.preview.len(), 1, "{:?}", plan.preview);
    plan.preview.remove(0)
}

#[tokio::test]
async fn each_action_needs_its_right() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let others = entries(&state, SOMEONE_ELSE).await;
    comment(&state, others.published).await;

    // Whether the person may: edit others' entries, make public, and manage
    // categories, tags and comments.
    for (id, edits_others, publishes, manages) in [
        (EDITOR, true, true, true),
        (AUTHOR, false, true, false),
        (CONTRIBUTOR, false, false, false),
    ] {
        let who = person(&state, id).await;
        let own = entries(&state, id).await;

        let mut cases: Vec<(Action, bool)> = Vec::new();
        cases.extend(editing(&own).into_iter().map(|a| (a, true)));
        cases.extend(making_public(&own).into_iter().map(|a| (a, publishes)));
        cases.extend(editing(&others).into_iter().map(|a| (a, edits_others)));
        cases.extend(
            making_public(&others)
                .into_iter()
                .map(|a| (a, edits_others && publishes)),
        );
        cases.extend(on_terms_and_comments().into_iter().map(|a| (a, manages)));
        assert_eq!(cases.len(), 24, "15 actions, 9 of them on two entries");

        for (action, allowed) in cases {
            let result = checked(&state, &who, std::slice::from_ref(&action)).await;
            match result {
                Ok(Checked::Plan(plan)) if allowed => {
                    assert!(!plan.preview.is_empty(), "{id}: {action:?}");
                }
                Err(refusal) if !allowed => {
                    assert_eq!(refusal.kind, RefusalKind::Right, "{id}: {action:?}");
                    assert_eq!(refusal.step, Some(1), "{id}: {action:?}");
                }
                other => panic!("{id}, allowed {allowed}: {action:?} gave {other:?}"),
            }
        }
    }
}

/// A key holds only the rights it was given, not those of its owner.
#[tokio::test]
async fn a_key_has_only_its_own_rights() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let own = entries(&state, EDITOR).await;
    let others = entries(&state, SOMEONE_ELSE).await;
    comment(&state, own.published).await;

    let hash = ApiKeyPrincipal::hash_raw("vy_plan_editor_key");
    let keys = ApiKeysRepo::new(state.pool.clone());
    keys.insert(97_530, EDITOR, "plan", &hash, &json!(["edit_posts"]))
        .await
        .unwrap();
    let (key, user) = keys.resolve(&hash).await.unwrap();
    let who = Principal::ApiKey(ApiKeyPrincipal { key, user });

    for action in editing(&own) {
        plan(&state, &who, &[action]).await;
    }
    let refused = making_public(&own)
        .into_iter()
        .chain(editing(&others))
        .chain(on_terms_and_comments());
    for action in refused {
        let refusal = refusal(&state, &who, std::slice::from_ref(&action)).await;
        assert_eq!(refusal.kind, RefusalKind::Right, "{action:?}");
    }
}

/// A hash of the rows of every table.
async fn contents(db: &TestDb) -> BTreeMap<String, String> {
    let tables: Vec<(String, String)> = sqlx::query_as(
        "SELECT table_schema::text, table_name::text
           FROM information_schema.tables
          WHERE table_type = 'BASE TABLE'
            AND table_schema NOT IN ('pg_catalog', 'information_schema')",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert!(tables.len() > 30, "{}", tables.len());
    let mut contents = BTreeMap::new();
    for (schema, table) in tables {
        let sql = format!(
            r#"SELECT count(*) || ' ' || coalesce(md5(string_agg(t::text, '|' ORDER BY t::text)), '')
                 FROM "{schema}"."{table}" t"#
        );
        let hash: String = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(db.pool())
            .await
            .unwrap();
        contents.insert(table, hash);
    }
    contents
}

#[tokio::test]
async fn the_check_writes_nothing() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let own = entries(&state, EDITOR).await;
    comment(&state, own.published).await;
    let editor = person(&state, EDITOR).await;
    let contributor = person(&state, CONTRIBUTOR).await;
    let before = contents(&db).await;
    assert!(before["posts"].starts_with("4 "), "{}", before["posts"]);

    for action in editing(&own)
        .into_iter()
        .chain(making_public(&own))
        .chain(on_terms_and_comments())
    {
        plan(&state, &editor, std::slice::from_ref(&action)).await;
        refusal(&state, &contributor, &[action]).await;
    }

    assert_eq!(contents(&db).await, before);

    // The comparison does see a change.
    state.posts.trash(own.draft).await.unwrap();
    assert_ne!(contents(&db).await, before);
}

#[tokio::test]
async fn a_plan_that_is_too_long_is_refused_before_anything_is_read() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let editor = person(&state, EDITOR).await;
    state.pool.close().await;
    let steps = vec![Action::Pin { posts: vec![1] }; 21];
    let refusal = refusal(&state, &editor, &steps).await;
    assert_eq!(refusal.kind, RefusalKind::TooLong);
}

#[tokio::test]
async fn an_item_that_does_not_exist_is_missing_and_not_an_error() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let editor = person(&state, EDITOR).await;
    for step in [
        Action::Trash { posts: vec![1] },
        Action::Approve { comments: vec![1] },
        Action::RenameTerm {
            term: TermRef::Id(1),
            name: "Latest".to_owned(),
        },
    ] {
        let refusal = refusal(&state, &editor, std::slice::from_ref(&step)).await;
        assert_eq!(refusal.kind, RefusalKind::Missing, "{step:?}");
    }
}

#[tokio::test]
async fn an_entry_synced_by_a_plugin_is_refused_with_the_place_to_edit_it() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let own = entries(&state, EDITOR).await;
    let editor = person(&state, EDITOR).await;
    let plugin = PluginsRepo::new(state.pool.clone())
        .create("notes-sync", "1.0.0", b"wasm", "00", &json!({}))
        .await
        .unwrap();
    let managed = ManagedRepo::new(state.pool.clone());
    for (id, edit_url) in [
        (own.draft, "https://notes.example.com/7"),
        (own.published, ""),
    ] {
        managed
            .upsert_row(id, plugin.id, &format!("note-{id}"), "h", edit_url)
            .await
            .unwrap();
    }

    let at_its_source = refusal(
        &state,
        &editor,
        &[Action::Trash {
            posts: vec![own.draft],
        }],
    )
    .await;
    assert_eq!(at_its_source.kind, RefusalKind::Managed);
    assert!(
        at_its_source.reason.contains("notes-sync")
            && at_its_source.reason.contains("https://notes.example.com/7"),
        "{}",
        at_its_source.reason
    );
    let no_link = refusal(
        &state,
        &editor,
        &[Action::Draft {
            posts: vec![own.published],
        }],
    )
    .await;
    assert_eq!(no_link.kind, RefusalKind::Managed);
    assert!(
        no_link.reason.contains("at its source"),
        "{}",
        no_link.reason
    );

    managed.set_detached(own.draft, true).await.unwrap();
    let detached = plan(
        &state,
        &editor,
        &[Action::Trash {
            posts: vec![own.draft],
        }],
    )
    .await;
    assert_eq!(detached.preview.len(), 1, "{:?}", detached.preview);
}

#[tokio::test]
async fn an_empty_required_field_stops_only_what_makes_an_entry_public() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let own = entries(&state, EDITOR).await;
    let editor = person(&state, EDITOR).await;
    ContentFieldsService::new(state.pool.clone())
        .create(
            "post",
            NewField {
                key: "city".to_owned(),
                label: "City of the event".to_owned(),
                help: String::new(),
                kind: FieldKind::Text,
                required: true,
                options: json!({}),
            },
        )
        .await
        .unwrap();

    for step in making_public(&own) {
        let refusal = refusal(&state, &editor, std::slice::from_ref(&step)).await;
        assert_eq!(refusal.kind, RefusalKind::Fields, "{step:?}");
        assert!(
            refusal.reason.contains("City of the event"),
            "{}",
            refusal.reason
        );
    }
    for step in editing(&own) {
        plan(&state, &editor, &[step]).await;
    }

    sqlx::query(r#"UPDATE posts SET meta = '{"fields": {"city": "Pune"}}' WHERE id = $1"#)
        .bind(own.draft)
        .execute(db.pool())
        .await
        .unwrap();
    for step in making_public(&own) {
        plan(&state, &editor, &[step]).await;
    }
}

#[tokio::test]
async fn an_entry_is_not_restored_to_an_address_that_is_in_use() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let editor = person(&state, EDITOR).await;
    let old = post(&state, EDITOR, "opening-hours", PostStatus::Draft).await;
    state.posts.trash(old).await.unwrap();
    let new = post(&state, EDITOR, "opening-hours", PostStatus::Published).await;

    let restore = Action::Restore { posts: vec![old] };
    let refusal = refusal(&state, &editor, std::slice::from_ref(&restore)).await;
    assert_eq!(refusal.kind, RefusalKind::State);
    assert!(
        refusal.reason.contains("opening-hours"),
        "{}",
        refusal.reason
    );

    // The plan may free the address itself.
    let steps = [Action::Trash { posts: vec![new] }, restore];
    assert_eq!(plan(&state, &editor, &steps).await.preview.len(), 2);
}

#[tokio::test]
async fn a_time_is_read_and_shown_in_the_zone_of_the_site() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let editor = person(&state, EDITOR).await;
    let entry = post(&state, EDITOR, "planned", PostStatus::Scheduled).await;
    let row = state.posts.get(entry).await.unwrap();
    let due: DateTime<Utc> = row.scheduled_for.unwrap();
    OptionsRepo::new(state.pool.clone())
        .set("timezone", &json!("Asia/Kolkata"))
        .await
        .unwrap();
    let there = |time: DateTime<Utc>| (time + Duration::minutes(330)).naive_utc();

    // The time it already has, as a clock in the site's zone shows it.
    let same = Action::Schedule {
        posts: vec![entry],
        at: there(due),
    };
    assert_eq!(
        checked(&state, &editor, &[same]).await,
        Ok(Checked::Nothing)
    );

    let line = only_line(
        &state,
        &editor,
        Action::Schedule {
            posts: vec![entry],
            at: there(due + Duration::days(1)),
        },
    )
    .await;
    let shown = there(due).format("%H:%M").to_string();
    assert!(
        line.now.contains(&shown) && line.will_be.contains(&shown),
        "{line:?} should show {shown}"
    );
}

/// An entry that was scheduled once keeps the old time in its row. It is not
/// scheduled now, so scheduling it for that same time is a change.
#[tokio::test]
async fn an_old_schedule_of_a_draft_does_not_count() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let editor = person(&state, EDITOR).await;
    let entry = post(&state, EDITOR, "postponed", PostStatus::Draft).await;
    let due = Utc::now() + Duration::days(2);
    sqlx::query("UPDATE posts SET scheduled_for = $2 WHERE id = $1")
        .bind(entry)
        .bind(due)
        .execute(db.pool())
        .await
        .unwrap();
    let line = only_line(
        &state,
        &editor,
        Action::Schedule {
            posts: vec![entry],
            at: due.naive_utc(),
        },
    )
    .await;
    assert_ne!(line.now, line.will_be);
    let pinned = only_line(&state, &editor, Action::Pin { posts: vec![entry] }).await;
    assert!(
        !pinned.now.contains(&due.format("%H:%M").to_string()),
        "{pinned:?}"
    );
}

#[tokio::test]
async fn a_merge_counts_the_entries_that_move() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    entries(&state, EDITOR).await;
    let editor = person(&state, EDITOR).await;
    let plan = plan(
        &state,
        &editor,
        &[Action::MergeTerms {
            term: TermRef::Id(NEWS),
            into: TermRef::Id(EVENTS),
        }],
    )
    .await;
    assert!(
        plan.preview.iter().any(|line| line.cannot_be_undone),
        "{:?}",
        plan.preview
    );
    let text = format!("{:?}", plan.preview);
    assert!(text.contains("News") && text.contains("Events"), "{text}");
    assert!(text.contains("4 entries will move to “Events”"), "{text}");
}
