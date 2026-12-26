//! Stored plans: nothing before the accept, exactly the preview after it, and
//! what stops a run.

use vyasa_common::AppError;
use vyasa_core::admin_plan::Item;
use vyasa_core::events::{self, Event};
use vyasa_db::repo::AdminPlansRepo;
use vyasa_themes::cache::{keys, CachedPage};

use super::*;
use crate::admin_plan::run::{
    accept, discard, prepare, view, Entry, Outcome, Prepared, View, CHANGED_MEANWHILE,
    CHANGED_SINCE, FAILED, INTERRUPTED, NOT_ALLOWED, NOT_ANSWERED, RIGHTS_CHANGED, SIGNED_OUT,
    UNANSWERED,
};
use crate::error::ApiResult;

mod meanwhile;

// ---------------------------------------------------------------- the helpers

/// Everything a plan can change, as it is in the database.
#[derive(Clone, Debug, PartialEq)]
struct Site {
    posts: BTreeMap<i64, PostState>,
    /// Name and slug.
    terms: BTreeMap<i64, (String, String)>,
    /// Status and text.
    comments: BTreeMap<i64, (String, String)>,
}

#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
struct PostState {
    id: i64,
    status: String,
    pinned: bool,
    at: Option<DateTime<Utc>>,
    title: String,
    slug: String,
    content: String,
    terms: Vec<i64>,
}

impl Site {
    fn post(&mut self, id: i64) -> &mut PostState {
        self.posts.get_mut(&id).unwrap()
    }
}

async fn site(db: &TestDb) -> Site {
    let posts: Vec<PostState> = sqlx::query_as(
        "SELECT p.id, p.status::text AS status, p.sticky AS pinned, p.scheduled_for AS at,
                p.title, p.slug, p.content::text AS content,
                ARRAY(SELECT r.term_id FROM term_relationships r
                       WHERE r.post_id = p.id ORDER BY r.term_id) AS terms
           FROM posts p",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let terms: Vec<(i64, String, String)> = sqlx::query_as("SELECT id, name, slug FROM terms")
        .fetch_all(db.pool())
        .await
        .unwrap();
    let comments: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id, status::text, content FROM comments")
            .fetch_all(db.pool())
            .await
            .unwrap();
    Site {
        posts: posts.into_iter().map(|post| (post.id, post)).collect(),
        terms: terms.into_iter().map(|(id, a, b)| (id, (a, b))).collect(),
        comments: comments
            .into_iter()
            .map(|(id, a, b)| (id, (a, b)))
            .collect(),
    }
}

async fn ready(state: &TestState, who: &Principal, steps: &[Action]) -> View {
    let repo = AdminPlansRepo::new(state.pool.clone());
    let id = repo.ask(who.user().id, "Please do this").await.unwrap();
    assert!(repo.start(id).await.unwrap().is_some());
    match prepare(state, who, id, steps).await {
        Ok(Prepared::Ready(view)) => view,
        Ok(other) => panic!("not a plan: {other:?}"),
        Err(error) => panic!("the plan was not stored: {:?}", error.0),
    }
}

async fn shown(state: &TestState, who: &Principal, id: i64) -> View {
    match view(state, who, id).await {
        Ok(view) => view,
        Err(error) => panic!("the plan was not read: {:?}", error.0),
    }
}

/// Accepts a plan and waits for the end of its run.
async fn run(state: &TestState, who: &Principal, id: i64) -> View {
    match accept(state, who, id).await {
        Ok(handle) => handle.await.unwrap(),
        Err(error) => panic!("the plan was not accepted: {:?}", error.0),
    }
    shown(state, who, id).await
}

fn error_of<T>(result: ApiResult<T>) -> AppError {
    match result {
        Ok(_) => panic!("this had to be refused"),
        Err(error) => error.0,
    }
}

fn outcomes(view: &View) -> Vec<Outcome> {
    view.results.iter().map(|entry| entry.outcome).collect()
}

/// Actor, target and detail of the audit entries of a plan, oldest first.
async fn audited(db: &TestDb, plan: i64) -> Vec<(Option<i64>, String, serde_json::Value)> {
    sqlx::query_as(
        "SELECT actor_id, target, detail FROM audit_log
          WHERE action = 'admin_plan.change' AND detail->>'plan' = $1
          ORDER BY created_at, id",
    )
    .bind(plan.to_string())
    .fetch_all(db.pool())
    .await
    .unwrap()
}

async fn sql(db: &TestDb, statements: String) {
    sqlx::raw_sql(sqlx::AssertSqlSafe(statements))
        .execute(db.pool())
        .await
        .unwrap();
}

fn publish(posts: &[i64]) -> Action {
    Action::Publish {
        posts: posts.to_vec(),
    }
}

/// Waits up to ten seconds for something another task does.
macro_rules! eventually {
    ($what:literal, $check:expr) => {{
        let mut tries = 0;
        while !$check {
            tries += 1;
            assert!(tries < 200, "did not happen: {}", $what);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }};
}

// ------------------------------------------------------- before and after it

#[tokio::test]
async fn nothing_changes_before_the_accept() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let on = entries(&state, EDITOR).await;
    comment(&state, on.published).await;
    let editor = person(&state, EDITOR).await;
    let mut actions = editing(&on);
    actions.extend(making_public(&on));
    actions.extend(on_terms_and_comments());
    assert_eq!(actions.len(), 15);

    let mut before = contents(&db).await;
    let mut plans = Vec::new();
    for action in actions {
        let plan = ready(&state, &editor, &[action]).await;
        assert_eq!(plan.status, "ready");
        assert!(!plan.preview.is_empty());
        assert!(outcomes(&plan).iter().all(|o| *o == Outcome::Waiting));
        assert_eq!(shown(&state, &editor, plan.id).await, plan);
        plans.push(plan.id);
    }
    assert!(discard(&state, &editor, plans[0]).await.is_ok());
    let mut after = contents(&db).await;
    assert_ne!(before.remove("admin_plans"), after.remove("admin_plans"));
    assert_eq!(after, before);

    let error = error_of(accept(&state, &editor, plans[0]).await);
    assert!(error.to_string().contains("was discarded"), "{error}");
}

/// Runs one action and compares the whole site with what it should be.
async fn runs(
    db: &TestDb,
    state: &TestState,
    step: Action,
    named: &[Item],
    expected: impl FnOnce(&mut Site),
) {
    let editor = person(state, EDITOR).await;
    let mut wanted = site(db).await;
    expected(&mut wanted);

    let plan = ready(state, &editor, std::slice::from_ref(&step)).await;
    let items: Vec<Item> = plan.preview.iter().map(|line| line.item).collect();
    assert_eq!(items, named, "{step:?}");
    let done = run(state, &editor, plan.id).await;
    assert_eq!(
        (done.status.as_str(), &done.reason),
        ("done", &None),
        "{step:?}: {done:?}"
    );
    let entries: Vec<Entry> = named
        .iter()
        .map(|item| Entry {
            step: 1,
            item: *item,
            outcome: Outcome::Changed,
            error: None,
        })
        .collect();
    assert_eq!(done.results, entries, "{step:?}");
    assert_eq!(site(db).await, wanted, "{step:?}");

    let audited = audited(db, plan.id).await;
    assert_eq!(audited.len(), named.len(), "{step:?}");
    assert!(audited.iter().all(|(actor, ..)| *actor == Some(EDITOR)));
}

/// Entries and a comment that no plan names: a run must leave them alone.
async fn unnamed(state: &TestState) {
    let other = entries(state, SOMEONE_ELSE).await;
    comment(state, other.published).await;
}

/// Two entries for one action, by different people.
async fn pair(state: &TestState, name: &str, status: PostStatus) -> [i64; 2] {
    let a = post(state, AUTHOR, &format!("{name}-a"), status).await;
    let b = post(state, EDITOR, &format!("{name}-b"), status).await;
    [a, b]
}

fn items(ids: [i64; 2]) -> [Item; 2] {
    ids.map(Item::Post)
}

fn status(ids: [i64; 2], status: &'static str) -> impl FnOnce(&mut Site) {
    move |site| {
        for id in ids {
            status.clone_into(&mut site.post(id).status);
        }
    }
}

fn pinned(ids: [i64; 2], pinned: bool) -> impl FnOnce(&mut Site) {
    move |site| {
        for id in ids {
            site.post(id).pinned = pinned;
        }
    }
}

fn with_terms(ids: [i64; 2], terms: Vec<i64>) -> impl FnOnce(&mut Site) {
    move |site| {
        for id in ids {
            site.post(id).terms.clone_from(&terms);
        }
    }
}

#[tokio::test]
async fn an_accept_moves_exactly_the_named_entries() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    unnamed(&state).await;
    let at = next_week().date().and_hms_opt(9, 0, 0).unwrap();

    let ids = pair(&state, "publish", PostStatus::Draft).await;
    let step = publish(&ids);
    runs(&db, &state, step, &items(ids), status(ids, "published")).await;
    let ids = pair(&state, "schedule", PostStatus::Draft).await;
    let posts = ids.to_vec();
    let step = Action::Schedule { posts, at };
    runs(&db, &state, step, &items(ids), |site| {
        status(ids, "scheduled")(site);
        for id in ids {
            site.post(id).at = Some(at.and_utc());
        }
    })
    .await;
    let ids = pair(&state, "draft", PostStatus::Published).await;
    let posts = ids.to_vec();
    let step = Action::Draft { posts };
    runs(&db, &state, step, &items(ids), status(ids, "draft")).await;
    let ids = pair(&state, "trash", PostStatus::Published).await;
    let posts = ids.to_vec();
    let step = Action::Trash { posts };
    runs(&db, &state, step, &items(ids), status(ids, "trash")).await;
    let ids = pair(&state, "restore", PostStatus::Draft).await;
    for id in ids {
        state.posts.trash(id).await.unwrap();
    }
    let posts = ids.to_vec();
    let step = Action::Restore { posts };
    runs(&db, &state, step, &items(ids), status(ids, "draft")).await;
}

#[tokio::test]
async fn an_accept_pins_and_files_exactly_the_named_entries() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    unnamed(&state).await;

    let ids = pair(&state, "pin", PostStatus::Published).await;
    let posts = ids.to_vec();
    let step = Action::Pin { posts };
    runs(&db, &state, step, &items(ids), pinned(ids, true)).await;
    let ids = pair(&state, "unpin", PostStatus::Published).await;
    let repo = PostsRepo::new(state.pool.clone());
    for id in ids {
        repo.set_sticky(id, true).await.unwrap();
    }
    let posts = ids.to_vec();
    let step = Action::Unpin { posts };
    runs(&db, &state, step, &items(ids), pinned(ids, false)).await;
    let ids = pair(&state, "add", PostStatus::Draft).await;
    let step = Action::AddTerms {
        posts: ids.to_vec(),
        terms: vec![TermRef::Id(EVENTS)],
    };
    let both = with_terms(ids, vec![NEWS, EVENTS]);
    runs(&db, &state, step, &items(ids), both).await;
    let ids = pair(&state, "remove", PostStatus::Draft).await;
    let step = Action::RemoveTerms {
        posts: ids.to_vec(),
        terms: vec![TermRef::Id(NEWS)],
    };
    runs(&db, &state, step, &items(ids), with_terms(ids, Vec::new())).await;
}

#[tokio::test]
async fn an_accept_moderates_exactly_the_named_comment() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    unnamed(&state).await;

    // One after the other on the same one.
    let comments = vec![COMMENT];
    let named = [Item::Comment(COMMENT)];
    let becomes = |status: &'static str| {
        move |site: &mut Site| {
            status.clone_into(&mut site.comments.get_mut(&COMMENT).unwrap().0);
        }
    };
    let step = Action::Approve {
        comments: comments.clone(),
    };
    runs(&db, &state, step, &named, becomes("approved")).await;
    let step = Action::Spam {
        comments: comments.clone(),
    };
    runs(&db, &state, step, &named, becomes("spam")).await;
    let step = Action::TrashComment { comments };
    runs(&db, &state, step, &named, becomes("trash")).await;
}

#[tokio::test]
async fn an_accept_creates_exactly_the_named_term() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    unnamed(&state).await;

    // The new one gets an id nobody knows before.
    let editor = person(&state, EDITOR).await;
    let before = site(&db).await;
    let create = Action::CreateTerm {
        name: "Recipes".to_owned(),
        kind: Kind::Tag,
    };
    let plan = ready(&state, &editor, &[create]).await;
    let done = run(&state, &editor, plan.id).await;
    assert_eq!(done.status, "done", "{done:?}");
    assert_eq!(done.results[0].item, Item::Term(TermRef::Step(1)));
    let mut after = site(&db).await;
    let new: Vec<i64> = after
        .terms
        .keys()
        .filter(|id| !before.terms.contains_key(id))
        .copied()
        .collect();
    assert_eq!(new.len(), 1);
    let created = after.terms.remove(&new[0]).unwrap();
    assert_eq!(created, ("Recipes".to_owned(), "recipes".to_owned()));
    assert_eq!(after, before);
    let target = &audited(&db, plan.id).await[0].1;
    assert_eq!(*target, format!("term:{}", new[0]));
}

#[tokio::test]
async fn an_accept_renames_and_merges_exactly_the_named_term() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    unnamed(&state).await;
    // Filed under both terms: the merge must not file them twice.
    let ids = pair(&state, "both", PostStatus::Draft).await;
    let step = Action::AddTerms {
        posts: ids.to_vec(),
        terms: vec![TermRef::Id(EVENTS)],
    };
    let both = with_terms(ids, vec![NEWS, EVENTS]);
    runs(&db, &state, step, &items(ids), both).await;

    let step = Action::RenameTerm {
        term: TermRef::Id(NEWS),
        name: "Latest".to_owned(),
    };
    let named = [Item::Term(TermRef::Id(NEWS))];
    runs(&db, &state, step, &named, |site| {
        "Latest".clone_into(&mut site.terms.get_mut(&NEWS).unwrap().0);
    })
    .await;
    let step = Action::MergeTerms {
        term: TermRef::Id(NEWS),
        into: TermRef::Id(EVENTS),
    };
    runs(&db, &state, step, &named, |site| {
        site.terms.remove(&NEWS);
        for post in site.posts.values_mut() {
            if post.terms.contains(&NEWS) {
                post.terms = vec![EVENTS];
            }
        }
    })
    .await;
}

// --------------------------------------------------------- what stops a run

#[tokio::test]
async fn rights_taken_away_after_the_preview_stop_the_run() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let users = UsersRepo::new(state.pool.clone());
    for by_role in [true, false] {
        users.set_role(AUTHOR, Role::Author).await.unwrap();
        let slug = format!("draft-{by_role}");
        let draft = post(&state, AUTHOR, &slug, PostStatus::Draft).await;
        let author = person(&state, AUTHOR).await;
        let plan = ready(&state, &author, &[publish(&[draft])]).await;

        if by_role {
            users.set_role(AUTHOR, Role::Contributor).await.unwrap();
        } else {
            sql(
                &db,
                format!(
                    r#"UPDATE users SET meta = '{{"disabled_caps": ["publish_posts"]}}'
                        WHERE id = {AUTHOR}"#
                ),
            )
            .await;
        }
        let before = site(&db).await;
        let stopped = run(&state, &person(&state, AUTHOR).await, plan.id).await;
        assert_eq!(stopped.status, "stopped", "{by_role}");
        assert_eq!(stopped.reason.as_deref(), Some(RIGHTS_CHANGED), "{by_role}");
        assert_eq!(outcomes(&stopped), [Outcome::NotTried], "{by_role}");
        assert_eq!(site(&db).await, before, "{by_role}");
    }
}

#[tokio::test]
async fn an_item_changed_after_the_preview_stops_the_run_before_any_write() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let on = entries(&state, EDITOR).await;
    comment(&state, on.published).await;
    let editor = person(&state, EDITOR).await;
    let draft = on.draft;
    // Each change leaves what the preview says as it was.
    for (step, change) in [
        (
            publish(&[draft]),
            format!(
                r#"UPDATE posts SET updated_at = now() + interval '1 second',
                          content = '[{{"type": "paragraph"}}]' WHERE id = {draft}"#
            ),
        ),
        (
            Action::RenameTerm {
                term: TermRef::Id(NEWS),
                name: "Latest".to_owned(),
            },
            format!("UPDATE terms SET slug = 'news-2' WHERE id = {NEWS}"),
        ),
        (
            Action::Approve {
                comments: vec![COMMENT],
            },
            format!("UPDATE comments SET content = 'Buy this' WHERE id = {COMMENT}"),
        ),
    ] {
        // The first step has not changed, and must not be made either.
        let pin = Action::Pin {
            posts: vec![on.published],
        };
        let plan = ready(&state, &editor, &[pin, step.clone()]).await;
        sql(&db, change).await;
        let before = site(&db).await;
        let stopped = run(&state, &editor, plan.id).await;
        assert_eq!(stopped.status, "stopped", "{step:?}");
        assert_eq!(stopped.reason.as_deref(), Some(CHANGED_SINCE), "{step:?}");
        assert_eq!(
            outcomes(&stopped),
            [Outcome::NotTried, Outcome::NotTried],
            "{step:?}"
        );
        assert_eq!(site(&db).await, before, "{step:?}");
        assert_eq!(audited(&db, plan.id).await, [], "{step:?}");
    }
}

/// A draft that holds the address of an entry in the trash, and a plan that
/// moves it out of the way, pins the other entry, and puts both back.
async fn out_of_the_way(state: &TestState) -> ([i64; 2], [Action; 5]) {
    let trashed = post(state, EDITOR, "shared", PostStatus::Draft).await;
    state.posts.trash(trashed).await.unwrap();
    let holder = post(state, EDITOR, "shared", PostStatus::Draft).await;
    let steps = [
        Action::Trash {
            posts: vec![holder],
        },
        Action::Restore {
            posts: vec![trashed],
        },
        Action::Pin {
            posts: vec![trashed],
        },
        Action::Trash {
            posts: vec![trashed],
        },
        Action::Restore {
            posts: vec![holder],
        },
    ];
    ([holder, trashed], steps)
}

#[tokio::test]
async fn an_item_that_ends_as_it_was_is_shown_and_put_back() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let ([holder, trashed], steps) = out_of_the_way(&state).await;
    let editor = person(&state, EDITOR).await;
    let mut wanted = site(&db).await;
    wanted.post(trashed).pinned = true;

    let plan = ready(&state, &editor, &steps).await;
    let items: Vec<Item> = plan.preview.iter().map(|line| line.item).collect();
    assert_eq!(items, [Item::Post(holder), Item::Post(trashed)]);
    assert_eq!(
        plan.preview[0].note.as_deref(),
        Some("changes on the way and ends as it is now")
    );
    let done = run(&state, &editor, plan.id).await;
    assert_eq!((done.status.as_str(), &done.reason), ("done", &None));
    let results: Vec<(Item, Outcome)> = done.results.iter().map(|e| (e.item, e.outcome)).collect();
    assert_eq!(
        results,
        [holder, trashed, trashed, trashed, holder].map(|id| (Item::Post(id), Outcome::Changed))
    );
    assert_eq!(site(&db).await, wanted);
}

#[tokio::test]
async fn a_run_stopped_on_the_way_names_the_item_it_left_changed() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let ([holder, trashed], steps) = out_of_the_way(&state).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &steps).await;
    let mut wanted = site(&db).await;
    "trash".clone_into(&mut wanted.post(holder).status);
    "draft".clone_into(&mut wanted.post(trashed).status);
    sql(
        &db,
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$;
         CREATE TRIGGER refuse BEFORE UPDATE OF sticky ON posts
           FOR EACH ROW WHEN (NEW.sticky) EXECUTE FUNCTION refuse();"
            .to_owned(),
    )
    .await;

    let stopped = run(&state, &editor, plan.id).await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.reason.as_deref(), Some(FAILED));
    let results: Vec<(Item, Outcome)> = stopped
        .results
        .iter()
        .map(|e| (e.item, e.outcome))
        .collect();
    assert_eq!(
        results,
        [
            (Item::Post(holder), Outcome::Changed),
            (Item::Post(trashed), Outcome::Changed),
            (Item::Post(trashed), Outcome::Failed),
            (Item::Post(trashed), Outcome::NotTried),
            (Item::Post(holder), Outcome::NotTried),
        ]
    );
    assert_eq!(site(&db).await, wanted);
}

#[tokio::test]
async fn a_failure_stops_the_run_and_names_what_was_changed() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let mut drafts = Vec::new();
    for n in 1..=5 {
        drafts.push(post(&state, EDITOR, &format!("draft-{n}"), PostStatus::Draft).await);
    }
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&drafts)]).await;
    let mut wanted = site(&db).await;
    for id in &drafts[..2] {
        "published".clone_into(&mut wanted.post(*id).status);
    }
    sql(
        &db,
        format!(
            "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$;
             CREATE TRIGGER refuse BEFORE UPDATE ON posts
               FOR EACH ROW WHEN (NEW.id = {}) EXECUTE FUNCTION refuse();",
            drafts[2]
        ),
    )
    .await;

    let stopped = run(&state, &editor, plan.id).await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.reason.as_deref(), Some(FAILED));
    let items: Vec<Item> = stopped.results.iter().map(|e| e.item).collect();
    let named: Vec<Item> = drafts.iter().copied().map(Item::Post).collect();
    assert_eq!(items, named);
    assert_eq!(
        outcomes(&stopped),
        [
            Outcome::Changed,
            Outcome::Changed,
            Outcome::Failed,
            Outcome::NotTried,
            Outcome::NotTried
        ]
    );
    let errors: Vec<Option<&str>> = stopped.results.iter().map(|e| e.error.as_deref()).collect();
    assert_eq!(errors, [None, None, Some(NOT_ANSWERED), None, None]);
    assert_eq!(site(&db).await, wanted);
    let targets: Vec<String> = audited(&db, plan.id)
        .await
        .into_iter()
        .map(|(_, target, _)| target)
        .collect();
    assert_eq!(
        targets,
        [format!("post:{}", drafts[0]), format!("post:{}", drafts[1])]
    );
}

#[tokio::test]
async fn a_post_someone_has_open_stops_the_run() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let a = post(&state, EDITOR, "a", PostStatus::Draft).await;
    let b = post(&state, EDITOR, "b", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[a, b])]).await;
    let before = site(&db).await;
    sql(
        &db,
        format!(
            "INSERT INTO post_locks (post_id, user_id, display_name)
             VALUES ({b}, {SOMEONE_ELSE}, 'someone')"
        ),
    )
    .await;

    let waiting = run(&state, &editor, plan.id).await;
    assert_eq!(waiting.status, "ready");
    let reason = waiting.reason.unwrap();
    assert!(
        reason.contains("someone has “The b entry” open"),
        "{reason}"
    );
    assert_eq!(site(&db).await, before);

    // The plan can be accepted again when the entry is closed.
    sql(&db, "DELETE FROM post_locks".to_owned()).await;
    let done = run(&state, &editor, plan.id).await;
    assert_eq!((done.status.as_str(), done.reason), ("done", None));
}

#[tokio::test]
async fn a_failed_read_of_the_terms_does_not_remove_them() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let pinned = post(&state, EDITOR, "pinned", PostStatus::Published).await;
    let filed = post(&state, EDITOR, "filed", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let steps = [
        Action::Pin {
            posts: vec![pinned],
        },
        Action::AddTerms {
            posts: vec![filed],
            terms: vec![TermRef::Id(EVENTS)],
        },
    ];
    let plan = ready(&state, &editor, &steps).await;
    let mut wanted = site(&db).await;
    wanted.post(pinned).pinned = true;
    // The terms can be read until the first step is made, and not after it.
    sql(
        &db,
        "CREATE FUNCTION lose_terms() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN ALTER TABLE term_relationships RENAME TO lost; RETURN NULL; END $$;
         CREATE TRIGGER lose_terms AFTER UPDATE OF sticky ON posts
           FOR EACH ROW EXECUTE FUNCTION lose_terms();"
            .to_owned(),
    )
    .await;

    let stopped = run(&state, &editor, plan.id).await;
    sql(
        &db,
        "ALTER TABLE lost RENAME TO term_relationships".to_owned(),
    )
    .await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(outcomes(&stopped), [Outcome::Changed, Outcome::Failed]);
    assert_eq!(site(&db).await, wanted);
    assert_eq!(wanted.post(filed).terms, [NEWS]);
}

/// Runs a plan that pins an entry and then takes `second`, with `statement`
/// executed by the database at the moment of the pin. Checks that the pin is
/// all that was done, and gives the reason the second change failed.
async fn cut_short(
    db: &TestDb,
    state: &TestState,
    pinned: i64,
    second: Action,
    statement: &str,
) -> String {
    let editor = person(state, EDITOR).await;
    let pin = Action::Pin {
        posts: vec![pinned],
    };
    let plan = ready(state, &editor, &[pin, second]).await;
    let mut wanted = site(db).await;
    wanted.post(pinned).pinned = true;
    sql(
        db,
        format!(
            "CREATE FUNCTION meanwhile() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN {statement}; RETURN NULL; END $$;
             CREATE TRIGGER meanwhile AFTER UPDATE OF sticky ON posts
               FOR EACH ROW EXECUTE FUNCTION meanwhile();"
        ),
    )
    .await;

    let stopped = run(state, &editor, plan.id).await;
    sql(
        db,
        "DROP TRIGGER meanwhile ON posts; DROP FUNCTION meanwhile()".to_owned(),
    )
    .await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.reason.as_deref(), Some(FAILED));
    assert_eq!(outcomes(&stopped), [Outcome::Changed, Outcome::Failed]);
    assert_eq!(site(db).await, wanted);
    assert_eq!(audited(db, plan.id).await.len(), 1);
    stopped.results[1].error.clone().unwrap()
}

#[tokio::test]
async fn a_right_taken_away_during_the_run_stops_it() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let pinned = post(&state, EDITOR, "pinned", PostStatus::Published).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    comment(&state, pinned).await;
    // Each needs a right that a contributor does not have.
    for second in [
        publish(&[draft]),
        Action::Schedule {
            posts: vec![draft],
            at: next_week(),
        },
        Action::CreateTerm {
            name: "Offers".to_owned(),
            kind: Kind::Tag,
        },
        Action::RenameTerm {
            term: TermRef::Id(EVENTS),
            name: "Dates".to_owned(),
        },
        Action::MergeTerms {
            term: TermRef::Id(EVENTS),
            into: TermRef::Id(NEWS),
        },
        Action::Approve {
            comments: vec![COMMENT],
        },
    ] {
        let what = format!("{second:?}");
        let demote = format!("UPDATE users SET role = 'contributor' WHERE id = {EDITOR}");
        let why = cut_short(&db, &state, pinned, second, &demote).await;
        assert_eq!(why, NOT_ALLOWED, "{what}");
        UsersRepo::new(state.pool.clone())
            .set_role(EDITOR, Role::Editor)
            .await
            .unwrap();
        PostsRepo::new(state.pool.clone())
            .set_sticky(pinned, false)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_owner_who_loses_the_sign_in_during_the_run_stops_it() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let pinned = post(&state, EDITOR, "pinned", PostStatus::Published).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    for ended in [
        format!("DELETE FROM sessions WHERE user_id = {EDITOR}"),
        format!("UPDATE users SET suspended_at = now() WHERE id = {EDITOR}"),
    ] {
        let trash = Action::Trash { posts: vec![draft] };
        let why = cut_short(&db, &state, pinned, trash, &ended).await;
        assert_eq!(why, SIGNED_OUT, "{ended}");
        PostsRepo::new(state.pool.clone())
            .set_sticky(pinned, false)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn an_item_changed_or_opened_during_the_run_is_left_alone() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let pinned = post(&state, EDITOR, "pinned", PostStatus::Published).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let touched =
        format!("UPDATE posts SET updated_at = now() + interval '1 second' WHERE id = {draft}");
    let why = cut_short(&db, &state, pinned, publish(&[draft]), &touched).await;
    assert_eq!(why, CHANGED_MEANWHILE);

    PostsRepo::new(state.pool.clone())
        .set_sticky(pinned, false)
        .await
        .unwrap();
    let opened = format!(
        "INSERT INTO post_locks (post_id, user_id, display_name)
         VALUES ({draft}, {SOMEONE_ELSE}, 'someone')"
    );
    let why = cut_short(&db, &state, pinned, publish(&[draft]), &opened).await;
    assert_eq!(why, "someone has it open, so it was not changed.");
}

#[tokio::test]
async fn a_stored_plan_that_cannot_be_read_stops() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[draft])]).await;
    sql(
        &db,
        "UPDATE admin_plans SET steps = '[{\"no\": \"such step\"}]'".to_owned(),
    )
    .await;
    let before = site(&db).await;
    let stopped = run(&state, &editor, plan.id).await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(outcomes(&stopped), [Outcome::NotTried]);
    assert_eq!(site(&db).await, before);
}

#[tokio::test]
async fn a_discarded_plan_does_not_run() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[draft])]).await;
    let before = site(&db).await;
    assert!(discard(&state, &editor, plan.id).await.is_ok());
    let error = error_of(accept(&state, &editor, plan.id).await);
    assert!(error.to_string().contains("was discarded"), "{error}");
    assert_eq!(shown(&state, &editor, plan.id).await.status, "discarded");
    assert_eq!(site(&db).await, before);
}

#[tokio::test]
async fn the_sweep_expires_and_deletes_old_plans() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let late = ready(&state, &editor, &[publish(&[draft])]).await.id;
    let old = ready(&state, &editor, &[publish(&[draft])]).await.id;
    let fresh = ready(&state, &editor, &[publish(&[draft])]).await.id;
    sql(
        &db,
        format!(
            "UPDATE admin_plans SET expires_at = now() - interval '1 second'
              WHERE id IN ({late}, {old});
             UPDATE admin_plans SET created_at = now() - interval '31 days' WHERE id = {old}"
        ),
    )
    .await;

    let swept = AdminPlansRepo::new(state.pool.clone())
        .sweep(INTERRUPTED, UNANSWERED)
        .await
        .unwrap();
    assert_eq!((swept.interrupted, swept.expired, swept.deleted), (0, 2, 1));
    assert_eq!(shown(&state, &editor, late).await.status, "expired");
    assert_eq!(shown(&state, &editor, fresh).await.status, "ready");
    let error = error_of(view(&state, &editor, old).await);
    assert!(matches!(error, AppError::NotFound { .. }), "{error:?}");
}

// ----------------------------------------------------------- once, and whose

#[tokio::test]
async fn two_accepts_at_once_run_the_plan_once() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[draft])]).await;

    let (one, two) = tokio::join!(
        accept(&state, &editor, plan.id),
        accept(&state, &editor, plan.id)
    );
    let (handle, refused) = match (one, two) {
        (Ok(handle), refused) | (refused, Ok(handle)) => (handle, refused),
        (Err(error), Err(_)) => panic!("neither was accepted: {:?}", error.0),
    };
    let error = error_of(refused);
    assert!(matches!(error, AppError::Conflict { .. }), "{error:?}");
    handle.await.unwrap();
    assert_eq!(shown(&state, &editor, plan.id).await.status, "done");
    assert_eq!(audited(&db, plan.id).await.len(), 1);

    let error = error_of(accept(&state, &editor, plan.id).await);
    assert!(error.to_string().contains("already been run"), "{error}");
    assert_eq!(audited(&db, plan.id).await.len(), 1);
}

#[tokio::test]
async fn an_expired_plan_does_not_run() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[draft])]).await;
    // The hour starts when the plan is ready, not when it was asked for.
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert!(plan.expires_at - plan.created_at >= Duration::hours(1));
    assert!(plan.expires_at - now <= Duration::hours(1));
    sql(
        &db,
        "UPDATE admin_plans SET expires_at = now() - interval '1 second'".to_owned(),
    )
    .await;
    let before = site(&db).await;

    let error = error_of(accept(&state, &editor, plan.id).await);
    assert!(matches!(error, AppError::Conflict { .. }), "{error:?}");
    assert!(error.to_string().contains("has expired"), "{error}");
    assert_eq!(shown(&state, &editor, plan.id).await.status, "expired");
    assert_eq!(site(&db).await, before);
}

#[tokio::test]
async fn another_user_gets_404() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[draft])]).await;
    let before = site(&db).await;
    let users = UsersRepo::new(state.pool.clone());
    for role in [Role::Editor, Role::Admin] {
        users.set_role(SOMEONE_ELSE, role).await.unwrap();
        let other = person(&state, SOMEONE_ELSE).await;
        for error in [
            error_of(view(&state, &other, plan.id).await),
            error_of(accept(&state, &other, plan.id).await),
            error_of(discard(&state, &other, plan.id).await),
        ] {
            assert!(matches!(error, AppError::NotFound { .. }), "{error:?}");
        }
    }
    assert_eq!(site(&db).await, before);
    assert_eq!(shown(&state, &editor, plan.id).await, plan);
}

#[tokio::test]
async fn an_api_key_cannot_accept() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[draft])]).await;
    let keys = ApiKeysRepo::new(state.pool.clone());
    let hash = ApiKeyPrincipal::hash_raw("vy_accept");
    let rights = json!(["edit_posts", "edit_others_posts", "publish_posts"]);
    keys.insert(97_531, EDITOR, "accept", &hash, &rights)
        .await
        .unwrap();
    let (key, user) = keys.resolve(&hash).await.unwrap();
    let key = Principal::ApiKey(ApiKeyPrincipal { key, user });

    let error = error_of(accept(&state, &key, plan.id).await);
    assert!(matches!(error, AppError::Forbidden { .. }), "{error:?}");
    assert_eq!(shown(&state, &editor, plan.id).await, plan);
}

#[tokio::test]
async fn a_post_written_after_the_preview_is_not_touched() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let a = post(&state, EDITOR, "a", PostStatus::Draft).await;
    let b = post(&state, EDITOR, "b", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[a, b])]).await;
    // Just like the two of the plan: a draft of the same person under NEWS.
    post(&state, EDITOR, "c", PostStatus::Draft).await;
    let mut wanted = site(&db).await;
    for id in [a, b] {
        "published".clone_into(&mut wanted.post(id).status);
    }
    assert_eq!(run(&state, &editor, plan.id).await.status, "done");
    assert_eq!(site(&db).await, wanted);
}

#[tokio::test]
async fn an_interrupted_run_is_not_continued() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let a = post(&state, EDITOR, "a", PostStatus::Draft).await;
    let b = post(&state, EDITOR, "b", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[a, b])]).await;
    // A server that stopped in the middle of the first change.
    let repo = AdminPlansRepo::new(state.pool.clone());
    assert!(repo.claim(plan.id, EDITOR).await.unwrap().is_some());
    let mut results = plan.results.clone();
    results[0].outcome = Outcome::Changing;
    let results = json!(results);
    assert!(repo.progress(plan.id, &results).await.unwrap());
    let before = site(&db).await;

    // A run that is still heard of is left alone.
    assert_eq!(
        repo.sweep(INTERRUPTED, UNANSWERED)
            .await
            .unwrap()
            .interrupted,
        0
    );
    assert_eq!(shown(&state, &editor, plan.id).await.status, "running");

    sql(
        &db,
        "UPDATE admin_plans SET progress_at = now() - interval '10 minutes'".to_owned(),
    )
    .await;
    assert_eq!(
        repo.sweep(INTERRUPTED, UNANSWERED)
            .await
            .unwrap()
            .interrupted,
        1
    );
    let stopped = shown(&state, &editor, plan.id).await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.reason.as_deref(), Some(INTERRUPTED));
    assert_eq!(outcomes(&stopped), [Outcome::Unsure, Outcome::NotTried]);

    // Neither another accept nor a late report brings it back.
    let error = error_of(accept(&state, &editor, plan.id).await);
    assert!(error.to_string().contains("already been run"), "{error}");
    assert!(!repo.progress(plan.id, &results).await.unwrap());
    assert_eq!(shown(&state, &editor, plan.id).await, stopped);
    assert_eq!(site(&db).await, before);
}

#[tokio::test]
async fn a_request_still_in_the_queue_is_not_ended_as_one_without_an_answer() {
    async fn aged(db: &TestDb, interval: &str) {
        sql(
            db,
            format!(
                "UPDATE admin_plans SET created_at = now() - interval '{interval}',
                 progress_at = progress_at - interval '{interval}'"
            ),
        )
        .await;
    }
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let editor = person(&state, EDITOR).await;
    let repo = AdminPlansRepo::new(state.pool.clone());
    let started = repo.ask(EDITOR, "first").await.unwrap();
    let waiting = repo.ask(EDITOR, "second").await.unwrap();
    assert!(repo.start(started).await.unwrap().is_some());

    // Both are 40 minutes old: only the one that was started is given up.
    aged(&db, "40 minutes").await;
    let swept = repo.sweep(INTERRUPTED, UNANSWERED).await.unwrap();
    assert_eq!(swept.unanswered, 1);
    let failed = shown(&state, &editor, started).await;
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.reason.as_deref(), Some(UNANSWERED));
    assert_eq!(shown(&state, &editor, waiting).await.status, "queued");

    // After a day its job is lost.
    aged(&db, "25 hours").await;
    let swept = repo.sweep(INTERRUPTED, UNANSWERED).await.unwrap();
    assert_eq!(swept.unanswered, 1);
    assert_eq!(shown(&state, &editor, waiting).await.status, "failed");
    assert!(repo.start(waiting).await.unwrap().is_none());
}

// ------------------------------------------------------------- side effects

#[tokio::test]
async fn an_accepted_step_has_the_side_effects_of_the_route() {
    async fn revisions(db: &TestDb, id: i64) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM post_revisions WHERE post_id = $1")
            .bind(id)
            .fetch_one(db.pool())
            .await
            .unwrap()
    }
    fn plugin_failures(state: &TestState) -> u64 {
        crate::metrics::render(&state.metrics, &state.pool, None, None)
            .lines()
            .find_map(|line| line.strip_prefix("vyasa_plugin_dispatch_failures_total "))
            .unwrap()
            .parse()
            .unwrap()
    }

    let db = TestDb::new().await;
    let state = seeded(&db).await;
    OptionsRepo::new(state.pool.clone())
        .set("permalink_pattern", &json!("/{year}/{month}/{slug}"))
        .await
        .unwrap();
    // A private entry has an address, which moves when it becomes public.
    let entry = post(&state, EDITOR, "moved", PostStatus::Private).await;
    sql(
        &db,
        format!(
            "UPDATE posts SET published_at = NULL, created_at = '2025-01-15T12:00:00Z'
              WHERE id = {entry}"
        ),
    )
    .await;
    // A plugin that cannot be loaded: an event sent to it counts as failed.
    state
        .plugin_surface
        .note_v2(97_540, crate::plugin_hooks::FilterInterest::default())
        .await;
    crate::cache_invalidator::spawn(&state);
    let cache = state.render_cache.clone().unwrap();
    let home = keys::home("test-v1");
    cache.insert(&home, CachedPage::new("<p>old</p>"));
    let mut events = events::subscribe();
    let revisions_before = revisions(&db, entry).await;
    assert_eq!(plugin_failures(&state), 0);
    assert!(cache.get(&home).is_some());

    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[entry])]).await;
    let done = run(&state, &editor, plan.id).await;
    assert_eq!(done.status, "done", "{done:?}");

    let redirects: Vec<(String, String)> =
        sqlx::query_as("SELECT from_path, to_path FROM redirects")
            .fetch_all(db.pool())
            .await
            .unwrap();
    let month: String = sqlx::query_scalar(
        "SELECT to_char(published_at AT TIME ZONE 'UTC', 'YYYY/MM') FROM posts WHERE id = $1",
    )
    .bind(entry)
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(redirects.len(), 1, "{redirects:?}");
    assert_eq!(redirects[0].0.trim_end_matches('/'), "/2025/01/moved");
    assert_eq!(
        redirects[0].1.trim_end_matches('/'),
        format!("/{month}/moved")
    );
    assert!(revisions(&db, entry).await > revisions_before);
    eventually!("the event of the entry", {
        matches!(events.try_recv(), Ok(Event::Published(event)) if event.post_id == entry)
    });
    eventually!("the plugin event", plugin_failures(&state) > 0);
    eventually!("the page purge", cache.get(&home).is_none());
}
