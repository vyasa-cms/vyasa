//! What somebody else does between the preview and the accept, or while a plan
//! runs, and an audit log that cannot be written.

use super::*;
use crate::admin_plan::run::{NOT_LOGGED, SIGNED_OUT_BEFORE};

/// Runs `steps` with `statement` executed by the database as soon as the first
/// change is in the audit log, so after that change and before the next one.
async fn run_with(db: &TestDb, state: &TestState, steps: &[Action], statement: &str) -> View {
    let editor = person(state, EDITOR).await;
    let plan = ready(state, &editor, steps).await;
    sql(
        db,
        format!(
            "CREATE FUNCTION step_in() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN {statement}; RETURN NULL; END $$;
             CREATE TRIGGER step_in AFTER INSERT ON audit_log
               FOR EACH ROW WHEN (NEW.action = 'admin_plan.change')
               EXECUTE FUNCTION step_in();"
        ),
    )
    .await;
    let ended = run(state, &editor, plan.id).await;
    sql(
        db,
        "DROP TRIGGER step_in ON audit_log; DROP FUNCTION step_in()".to_owned(),
    )
    .await;
    ended
}

fn pin(post: i64) -> Action {
    Action::Pin { posts: vec![post] }
}

fn assert_left_alone(ended: &View, what: &str) {
    assert_eq!(ended.status, "stopped", "{what}");
    assert_eq!(ended.reason.as_deref(), Some(FAILED), "{what}");
    assert_eq!(
        outcomes(ended),
        [Outcome::Changed, Outcome::Failed],
        "{what}"
    );
    assert_eq!(
        ended.results[1].error.as_deref(),
        Some(CHANGED_MEANWHILE),
        "{what}"
    );
}

#[tokio::test]
async fn a_change_by_someone_else_after_a_change_of_the_run_is_noticed() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let entry = post(&state, EDITOR, "entry", PostStatus::Published).await;
    let mut wanted = site(&db).await;
    wanted.post(entry).pinned = true;
    "Theirs".clone_into(&mut wanted.post(entry).title);

    let steps = [pin(entry), Action::Draft { posts: vec![entry] }];
    let theirs = format!(
        "UPDATE posts SET title = 'Theirs', updated_at = now() + interval '1 second'
          WHERE id = {entry}"
    );
    let ended = run_with(&db, &state, &steps, &theirs).await;
    assert_left_alone(&ended, "the entry");
    assert_eq!(site(&db).await, wanted);
}

#[tokio::test]
async fn a_term_that_gained_something_during_the_run_is_not_merged_away() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let pinned = post(&state, EDITOR, "pinned", PostStatus::Published).await;
    let other = post(&state, EDITOR, "other", PostStatus::Draft).await;
    let filed = format!(
        "INSERT INTO term_relationships (post_id, term_id) VALUES ({other}, {EVENTS})
         ON CONFLICT DO NOTHING"
    );
    let child = format!(
        "INSERT INTO terms (id, taxonomy, name, slug, parent_id)
         VALUES (77, 'category', 'Fairs', 'fairs', {EVENTS})"
    );
    for (what, theirs, undo) in [
        (
            "an entry",
            filed.as_str(),
            format!("DELETE FROM term_relationships WHERE term_id = {EVENTS}"),
        ),
        (
            "a child term",
            child.as_str(),
            "DELETE FROM terms WHERE id = 77".to_owned(),
        ),
    ] {
        let merge = Action::MergeTerms {
            term: TermRef::Id(EVENTS),
            into: TermRef::Id(NEWS),
        };
        let ended = run_with(&db, &state, &[pin(pinned), merge], theirs).await;
        assert_left_alone(&ended, what);
        assert!(site(&db).await.terms.contains_key(&EVENTS), "{what}");
        sql(&db, undo).await;
        sql(
            &db,
            format!("UPDATE posts SET sticky = false WHERE id = {pinned}"),
        )
        .await;
    }

    // A new name takes nothing from the entry that was filed under it.
    let rename = Action::RenameTerm {
        term: TermRef::Id(EVENTS),
        name: "Dates".to_owned(),
    };
    let ended = run_with(&db, &state, &[pin(pinned), rename], &filed).await;
    assert_eq!((ended.status.as_str(), &ended.reason), ("done", &None));
    assert_eq!(site(&db).await.terms[&EVENTS].0, "Dates");
}

#[tokio::test]
async fn the_changes_of_the_run_itself_do_not_stop_it() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let entry = post(&state, EDITOR, "entry", PostStatus::Draft).await;
    let other = post(&state, EDITOR, "other", PostStatus::Draft).await;
    state
        .terms
        .change_post_terms(other, &[EVENTS], &[])
        .await
        .unwrap();
    let editor = person(&state, EDITOR).await;
    let known = site(&db).await;
    let made = TermRef::Step(1);
    let steps = [
        Action::CreateTerm {
            name: "Offers".to_owned(),
            kind: Kind::Category,
        },
        Action::AddTerms {
            posts: vec![entry],
            terms: vec![made, TermRef::Id(EVENTS)],
        },
        Action::MergeTerms {
            term: TermRef::Id(EVENTS),
            into: made,
        },
        Action::RemoveTerms {
            posts: vec![entry, other],
            terms: vec![TermRef::Id(NEWS)],
        },
        Action::MergeTerms {
            term: TermRef::Id(NEWS),
            into: made,
        },
        publish(&[entry]),
        pin(entry),
    ];
    let plan = ready(&state, &editor, &steps).await;
    let done = run(&state, &editor, plan.id).await;
    assert_eq!(
        (done.status.as_str(), &done.reason),
        ("done", &None),
        "{:?}",
        done.results
    );
    let now = site(&db).await;
    let new: Vec<i64> = now.terms.keys().copied().collect();
    assert_eq!(new.len(), 1);
    assert!(!known.terms.contains_key(&new[0]));
    assert_eq!(now.posts[&entry].terms, new);
    assert_eq!(now.posts[&other].terms, new);
    assert_eq!(now.posts[&entry].status, "published");
    assert!(now.posts[&entry].pinned);
}

#[tokio::test]
async fn an_accept_uses_the_rights_and_the_session_of_now() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let users = UsersRepo::new(state.pool.clone());
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    // As the request found the editor, before what happens below.
    let editor = person(&state, EDITOR).await;
    let before = site(&db).await;

    let plan = ready(&state, &editor, &[publish(&[draft])]).await;
    users.set_role(EDITOR, Role::Contributor).await.unwrap();
    let stopped = run(&state, &editor, plan.id).await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.reason.as_deref(), Some(RIGHTS_CHANGED));
    assert_eq!(outcomes(&stopped), [Outcome::NotTried]);
    assert_eq!(site(&db).await, before);
    users.set_role(EDITOR, Role::Editor).await.unwrap();

    let plan = ready(&state, &editor, &[publish(&[draft])]).await;
    sql(
        &db,
        format!("DELETE FROM sessions WHERE user_id = {EDITOR}"),
    )
    .await;
    let waiting = run(&state, &editor, plan.id).await;
    assert_eq!(waiting.status, "ready");
    assert_eq!(waiting.reason.as_deref(), Some(SIGNED_OUT_BEFORE));
    assert_eq!(site(&db).await, before);
    assert!(audited(&db, plan.id).await.is_empty());

    // Signed in again, the same plan can be accepted.
    let done = run(&state, &person(&state, EDITOR).await, plan.id).await;
    assert_eq!(done.status, "done");
    assert_eq!(site(&db).await.posts[&draft].status, "published");
}

#[tokio::test]
async fn a_new_zone_of_the_site_does_not_move_a_planned_moment() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let pinned = post(&state, EDITOR, "pinned", PostStatus::Published).await;
    let draft = post(&state, EDITOR, "draft", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let at = next_week();
    let schedule = Action::Schedule {
        posts: vec![draft],
        at,
    };
    let zone = |name: &str| {
        format!(
            "INSERT INTO options (key, value) VALUES ('timezone', '\"{name}\"')
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value"
        )
    };

    // Before the accept, the plan would mean another moment than was shown.
    sql(&db, zone("UTC")).await;
    let plan = ready(&state, &editor, std::slice::from_ref(&schedule)).await;
    sql(&db, zone("Asia/Kolkata")).await;
    let before = site(&db).await;
    let stopped = run(&state, &editor, plan.id).await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.reason.as_deref(), Some(CHANGED_SINCE));
    assert_eq!(site(&db).await, before);

    // During the run, the moment that was accepted counts.
    sql(&db, zone("UTC")).await;
    let steps = [pin(pinned), schedule];
    let done = run_with(&db, &state, &steps, &zone("Asia/Kolkata")).await;
    assert_eq!((done.status.as_str(), &done.reason), ("done", &None));
    let planned = site(&db).await.posts[&draft].at.unwrap();
    assert_eq!(planned.timestamp(), at.and_utc().timestamp());
}

/// Makes the audit log refuse the first `times` entries of a plan. A sequence
/// counts, because a refused entry does not take its number back.
async fn refuse_entries(db: &TestDb, times: i64) {
    sql(
        db,
        format!(
            "CREATE SEQUENCE tries;
             CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
               $$ BEGIN
                 IF nextval('tries') <= {times} THEN
                   RAISE EXCEPTION 'refused by the test';
                 END IF;
                 RETURN NEW;
               END $$;
             CREATE TRIGGER refuse BEFORE INSERT ON audit_log
               FOR EACH ROW WHEN (NEW.action = 'admin_plan.change')
               EXECUTE FUNCTION refuse();"
        ),
    )
    .await;
}

#[tokio::test]
async fn a_change_is_logged_once_when_the_first_try_fails() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let one = post(&state, EDITOR, "one", PostStatus::Draft).await;
    let two = post(&state, EDITOR, "two", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[one, two])]).await;
    refuse_entries(&db, 1).await;
    let done = run(&state, &editor, plan.id).await;
    assert_eq!((done.status.as_str(), &done.reason), ("done", &None));
    assert_eq!(audited(&db, plan.id).await.len(), 2);
}

#[tokio::test]
async fn a_change_that_cannot_be_logged_is_the_last_one() {
    let db = TestDb::new().await;
    let state = seeded(&db).await;
    let one = post(&state, EDITOR, "one", PostStatus::Draft).await;
    let two = post(&state, EDITOR, "two", PostStatus::Draft).await;
    let editor = person(&state, EDITOR).await;
    let plan = ready(&state, &editor, &[publish(&[one, two])]).await;
    let mut wanted = site(&db).await;
    "published".clone_into(&mut wanted.post(one).status);
    refuse_entries(&db, 1000).await;
    let stopped = run(&state, &editor, plan.id).await;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.reason.as_deref(), Some(NOT_LOGGED));
    assert_eq!(outcomes(&stopped), [Outcome::Changed, Outcome::NotTried]);
    assert_eq!(site(&db).await, wanted);
    assert!(audited(&db, plan.id).await.is_empty());
    let tries: i64 = sqlx::query_scalar("SELECT last_value FROM tries")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(tries, 3);
}
