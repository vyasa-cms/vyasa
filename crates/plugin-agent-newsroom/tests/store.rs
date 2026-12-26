//! Saved assignments, against a real database.
#![allow(clippy::unwrap_used)]

use serde_json::Value;
use sqlx::PgPool;
use vyasa_db::repo::NewsroomAssignmentsRepo;
use vyasa_plugin_agent_newsroom::store::{MAX_RUN_ATTEMPTS, RUN_LOST_AFTER_SECONDS};
use vyasa_plugin_agent_newsroom::{
    Actor, Assignment, Draft, HandoffError, NewsroomStore, Role, Run, RunStart, RunStep, Settings,
    State, StopReason, StoreError, TopicCheck, Verdict,
};
use vyasa_testkit::TestDb;

const EDITOR: Actor = Actor::Agent(Role::Editor);
const RESEARCHER: Actor = Actor::Agent(Role::Researcher);
const CHECKER: Actor = Actor::Agent(Role::FactChecker);
const PERSON: Actor = Actor::Person(7);
const ID: i64 = 1;

fn on() -> Settings {
    Settings {
        enabled: true,
        agents: Role::ALL.into(),
        ..Settings::default()
    }
}

fn draft(body: &str) -> Draft {
    Draft {
        title: "Title".into(),
        body: body.into(),
        sources: vec!["https://example.com/a".into()],
    }
}

fn verdict(body: &str, failed: u32) -> Verdict {
    Verdict {
        text_hash: draft(body).text_hash(),
        claims_checked: 5,
        claims_verified: 5 - failed,
        claims_failed: failed,
        dead_links: 0,
    }
}

fn store(db: &TestDb) -> NewsroomStore {
    NewsroomStore::new(NewsroomAssignmentsRepo::new(db.pool().clone()))
}

async fn assign(store: &NewsroomStore, id: i64) {
    store
        .assign(id, "topic", TopicCheck::Clear, EDITOR, &on())
        .await
        .unwrap();
}

async fn begin(store: &NewsroomStore, id: i64, step: RunStep, round: u32) -> RunStart {
    store
        .begin_run(id, step, round, 1_000, &on())
        .await
        .unwrap()
}

async fn started(store: &NewsroomStore, id: i64, step: RunStep, round: u32) -> Run {
    match begin(store, id, step, round).await {
        RunStart::Started(run) => run,
        other => panic!("not started: {other:?}"),
    }
}

async fn write_draft(store: &NewsroomStore, id: i64, round: u32) {
    let run = started(store, id, RunStep::Draft, round).await;
    store
        .finish_run(&run, 100, |a| {
            a.submit_draft(RESEARCHER, round, draft("one"), &on())
        })
        .await
        .unwrap();
}

async fn check(store: &NewsroomStore, id: i64, round: u32, failed: u32) {
    let run = started(store, id, RunStep::FactCheck, round).await;
    store
        .finish_run(&run, 100, |a| {
            a.record_verdict(CHECKER, round, verdict("one", failed), &on())
        })
        .await
        .unwrap();
}

async fn propose(store: &NewsroomStore, id: i64) {
    assign(store, id).await;
    write_draft(store, id, 1).await;
    check(store, id, 1, 0).await;
    let run = started(store, id, RunStep::Propose, 1).await;
    store
        .finish_run(&run, 100, |a| {
            a.propose(EDITOR, 1, TopicCheck::Clear, &on())
        })
        .await
        .unwrap();
}

async fn state(store: &NewsroomStore, id: i64) -> State {
    store.load(id).await.unwrap().state()
}

/// Ids of the assignments a person is told about.
async fn notices(pool: &PgPool) -> Vec<i64> {
    let payloads: Vec<Value> =
        sqlx::query_scalar("SELECT payload FROM jobs WHERE kind = 'newsroom_notice' ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    payloads
        .iter()
        .map(|p| p["assignment_id"].as_i64().unwrap())
        .collect()
}

/// Makes the running runs look as old as a lost one.
async fn age_runs(pool: &PgPool) {
    sqlx::query(
        "UPDATE newsroom_runs SET started_at = started_at - $1::bigint * interval '1 second'
         WHERE status = 'running'",
    )
    .bind(RUN_LOST_AFTER_SECONDS)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_post_goes_from_topic_to_release() {
    let db = TestDb::new().await;
    let store = store(&db);
    propose(&store, ID).await;
    let released = store
        .approve(ID, PERSON, &draft("one").text_hash(), &on())
        .await
        .unwrap();
    assert_eq!(released.release().unwrap().approved_by, 7);
    assert_eq!(released.spent_micros(), 300);
    assert_eq!(store.load(ID).await.unwrap(), released);
    assert!(notices(db.pool()).await.is_empty());
}

#[tokio::test]
async fn no_step_can_be_skipped() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    let before = store.load(ID).await.unwrap();
    for step in [RunStep::FactCheck, RunStep::Edit, RunStep::Propose] {
        let refused = store.begin_run(ID, step, 1, 1_000, &on()).await;
        assert!(
            matches!(
                refused,
                Err(StoreError::Refused(HandoffError::WrongState(_)))
            ),
            "{step:?}: {refused:?}"
        );
    }
    let hash = draft("one").text_hash();
    let refused = store.approve(ID, PERSON, &hash, &on()).await;
    assert!(matches!(
        refused,
        Err(StoreError::Refused(HandoffError::WrongState(_)))
    ));
    assert_eq!(store.load(ID).await.unwrap(), before);
}

/// The database refuses it too, whatever the code above it does.
#[tokio::test]
async fn the_database_refuses_an_unchecked_or_unapproved_release() {
    let db = TestDb::new().await;
    let store = store(&db);
    propose(&store, ID).await;
    for change in [
        "state = 'released', released_at = now(), released_hash = draft_hash",
        "state = 'released', released_at = now(), released_by = 7",
        "state = 'released', released_at = now(), released_by = 7,
         released_hash = repeat('0', 64)",
        "state = 'released', released_at = now(), released_by = 7,
         released_hash = draft_hash, checked_hash = NULL",
        "checked_hash = NULL",
        "draft_hash = repeat('0', 64)",
        "state = 'stopped'",
    ] {
        let sql = format!("UPDATE newsroom_assignments SET {change}");
        let refused = sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(db.pool())
            .await;
        let Err(error) = refused else {
            panic!("not refused: {change}");
        };
        assert!(
            error
                .as_database_error()
                .is_some_and(sqlx::error::DatabaseError::is_check_violation),
            "{change}: {error}"
        );
    }
}

#[tokio::test]
async fn a_changed_draft_loses_its_verdict() {
    let db = TestDb::new().await;
    let store = store(&db);
    propose(&store, ID).await;
    store
        .apply(ID, |a| a.edit(PERSON, draft("two"), &on()))
        .await
        .unwrap();
    let edited = store.load(ID).await.unwrap();
    assert_eq!(edited.state(), State::Drafted);
    assert!(edited.verdict().is_none());
    for body in ["one", "two"] {
        let hash = draft(body).text_hash();
        assert!(store.approve(ID, PERSON, &hash, &on()).await.is_err());
    }
    let checked: Option<String> =
        sqlx::query_scalar("SELECT checked_hash FROM newsroom_assignments")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(checked, None);
}

#[tokio::test]
async fn the_round_limit_stops_the_chain_and_tells_a_person() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    write_draft(&store, ID, 1).await;
    check(&store, ID, 1, 1).await;
    assert_eq!(state(&store, ID).await, State::Assigned);
    assert!(notices(db.pool()).await.is_empty());
    write_draft(&store, ID, 2).await;
    check(&store, ID, 2, 1).await;
    assert_eq!(
        state(&store, ID).await,
        State::Stopped(StopReason::FactCheck)
    );
    assert_eq!(notices(db.pool()).await, [ID]);
}

#[tokio::test]
async fn the_cost_limit_stops_the_chain_and_tells_a_person_once() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    let too_much = on().post_cost_cap_micros + 1;
    let start = store
        .begin_run(ID, RunStep::Draft, 1, too_much, &on())
        .await
        .unwrap();
    assert_eq!(start, RunStart::OverLimit);
    assert_eq!(state(&store, ID).await, State::Stopped(StopReason::Cost));
    assert_eq!(begin(&store, ID, RunStep::Draft, 1).await, RunStart::Ended);
    assert_eq!(notices(db.pool()).await, [ID]);
}

/// What earlier runs spent and what running ones may still spend both count.
#[tokio::test]
async fn the_cost_limit_adds_up_over_the_runs() {
    let db = TestDb::new().await;
    let store = store(&db);
    let settings = Settings {
        post_cost_cap_micros: 1_000,
        ..on()
    };
    let start = async |step, max| store.begin_run(ID, step, 1, max, &settings).await.unwrap();
    assign(&store, ID).await;
    let RunStart::Started(run) = start(RunStep::Draft, 600).await else {
        panic!("no draft");
    };
    store
        .finish_run(&run, 300, |a| {
            a.submit_draft(RESEARCHER, 1, draft("one"), &on())
        })
        .await
        .unwrap();
    let RunStart::Started(failed) = start(RunStep::FactCheck, 600).await else {
        panic!("300 spent and 600 more fit");
    };
    store.fail_run(&failed, 0).await.unwrap();
    let RunStart::Started(running) = start(RunStep::FactCheck, 600).await else {
        panic!("the failed run still holds its reservation");
    };
    // 200 fits beside the 300 spent, and beside the 600 reserved, not both.
    assert_eq!(start(RunStep::Edit, 200).await, RunStart::OverLimit);
    let stopped = State::Stopped(StopReason::Cost);
    assert_eq!(state(&store, ID).await, stopped);

    // Whatever comes afterwards is paid, but tells nobody again.
    store.fail_run(&running, 50).await.unwrap();
    let rejected = store.apply(ID, |a| a.reject(PERSON, &on())).await;
    assert!(matches!(rejected, Err(StoreError::Refused(_))));
    assert_eq!(state(&store, ID).await, stopped);
    assert_eq!(store.load(ID).await.unwrap().spent_micros(), 350);
    assert_eq!(notices(db.pool()).await, [ID]);
}

#[tokio::test]
async fn a_cost_that_cannot_be_stored_is_refused() {
    let db = TestDb::new().await;
    let store = store(&db);
    let settings = Settings {
        post_cost_cap_micros: u64::MAX,
        ..on()
    };
    assign(&store, ID).await;
    let refused = store
        .begin_run(ID, RunStep::Draft, 1, u64::MAX, &settings)
        .await;
    assert!(matches!(refused, Err(StoreError::CostTooLarge)));
    assert_eq!(state(&store, ID).await, State::Assigned);
}

#[tokio::test]
async fn a_topic_for_a_person_is_told_and_a_rejection_is_not() {
    let db = TestDb::new().await;
    let store = store(&db);
    store
        .assign(ID, "topic", TopicCheck::NeedsPerson, EDITOR, &on())
        .await
        .unwrap();
    assign(&store, 2).await;
    store.apply(2, |a| a.reject(PERSON, &on())).await.unwrap();
    assert_eq!(state(&store, 2).await, State::Stopped(StopReason::Rejected));
    assert_eq!(notices(db.pool()).await, [ID]);
}

#[tokio::test]
async fn a_repeated_job_starts_no_second_draft() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    let (a, b) = tokio::join!(
        begin(&store, ID, RunStep::Draft, 1),
        begin(&store, ID, RunStep::Draft, 1)
    );
    let run = match (a, b) {
        (RunStart::Started(run), RunStart::Running)
        | (RunStart::Running, RunStart::Started(run)) => run,
        other => panic!("not exactly one start: {other:?}"),
    };
    let submit = |a: &mut Assignment| a.submit_draft(RESEARCHER, 1, draft("one"), &on());
    store.finish_run(&run, 100, submit).await.unwrap();
    assert_eq!(
        begin(&store, ID, RunStep::Draft, 1).await,
        RunStart::Finished
    );
    // The same result handed in twice is not paid twice.
    assert!(matches!(
        store.finish_run(&run, 100, submit).await,
        Err(StoreError::RunEnded)
    ));
    assert_eq!(store.load(ID).await.unwrap().spent_micros(), 100);
}

#[tokio::test]
async fn a_failed_run_starts_again_until_the_limit() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    for attempt in 1..=MAX_RUN_ATTEMPTS {
        assert_eq!(state(&store, ID).await, State::Assigned, "{attempt}");
        let run = started(&store, ID, RunStep::Draft, 1).await;
        store.fail_run(&run, 10).await.unwrap();
    }
    let stopped = store.load(ID).await.unwrap();
    assert_eq!(stopped.state(), State::Stopped(StopReason::AgentFailed));
    assert_eq!(stopped.spent_micros(), 30);
    assert_eq!(notices(db.pool()).await, [ID]);
}

#[tokio::test]
async fn a_refused_result_is_paid_and_may_be_tried_again() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    let run = started(&store, ID, RunStep::Draft, 1).await;
    let refused = store
        .finish_run(&run, 100, |a| {
            a.submit_draft(RESEARCHER, 1, draft(" "), &on())
        })
        .await;
    assert!(matches!(
        refused,
        Err(StoreError::Refused(HandoffError::IncompleteDraft))
    ));
    assert_eq!(store.load(ID).await.unwrap().spent_micros(), 100);
    write_draft(&store, ID, 1).await;
}

#[tokio::test]
async fn a_lost_run_stops_the_chain_and_a_late_result_is_only_paid() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    let run = started(&store, ID, RunStep::Draft, 1).await;
    age_runs(db.pool()).await;
    assert_eq!(begin(&store, ID, RunStep::Draft, 1).await, RunStart::Ended);
    let stopped = State::Stopped(StopReason::AgentFailed);
    assert_eq!(state(&store, ID).await, stopped);
    let late = store
        .finish_run(&run, 100, |a| {
            a.submit_draft(RESEARCHER, 1, draft("one"), &on())
        })
        .await;
    assert!(matches!(late, Err(StoreError::Refused(_))));
    assert_eq!(state(&store, ID).await, stopped);
    assert_eq!(store.load(ID).await.unwrap().spent_micros(), 100);
    assert_eq!(notices(db.pool()).await, [ID]);
}

#[tokio::test]
async fn a_run_lost_beside_a_proposal_leaves_it_with_the_person() {
    let db = TestDb::new().await;
    let store = store(&db);
    propose(&store, ID).await;
    let run = started(&store, ID, RunStep::Edit, 1).await;
    age_runs(db.pool()).await;
    for _ in 0..2 {
        assert_eq!(begin(&store, ID, RunStep::Edit, 1).await, RunStart::Ended);
    }
    assert_eq!(state(&store, ID).await, State::Proposed);
    // Its worker was alive after all: the cost counts.
    store.fail_run(&run, 100).await.unwrap();
    assert_eq!(store.load(ID).await.unwrap().spent_micros(), 400);
    assert!(notices(db.pool()).await.is_empty());
}

#[tokio::test]
async fn a_failure_after_a_persons_edit_stops_nothing() {
    let db = TestDb::new().await;
    let store = store(&db);
    assign(&store, ID).await;
    write_draft(&store, ID, 1).await;
    for _ in 1..MAX_RUN_ATTEMPTS {
        let run = started(&store, ID, RunStep::FactCheck, 1).await;
        store.fail_run(&run, 0).await.unwrap();
    }
    let last = started(&store, ID, RunStep::FactCheck, 1).await;
    store
        .apply(ID, |a| a.edit(PERSON, draft("two"), &on()))
        .await
        .unwrap();
    store.fail_run(&last, 0).await.unwrap();
    assert_eq!(state(&store, ID).await, State::Drafted);
    assert!(notices(db.pool()).await.is_empty());
}

/// Only `approve` counts the posts of today, so no other way may release.
#[tokio::test]
async fn no_other_step_can_release_a_post() {
    let db = TestDb::new().await;
    let store = store(&db);
    propose(&store, ID).await;
    let hash = draft("one").text_hash();
    let release = |a: &mut Assignment| a.approve(PERSON, &hash, 0, &on()).map(|_| ());
    let refused = store.apply(ID, release).await;
    assert!(matches!(refused, Err(StoreError::ReleaseWithoutCount)));
    let run = started(&store, ID, RunStep::Edit, 1).await;
    let refused = store.finish_run(&run, 100, release).await;
    assert!(matches!(refused, Err(StoreError::ReleaseWithoutCount)));
    let kept = store.load(ID).await.unwrap();
    assert_eq!(kept.state(), State::Proposed);
    assert_eq!(kept.spent_micros(), 400);
}

#[tokio::test]
async fn two_releases_at_once_cannot_pass_the_daily_limit() {
    let db = TestDb::new().await;
    let store = store(&db);
    propose(&store, 1).await;
    propose(&store, 2).await;
    let (hash, settings) = (draft("one").text_hash(), on());
    let (a, b) = tokio::join!(
        store.approve(1, PERSON, &hash, &settings),
        store.approve(2, PERSON, &hash, &settings)
    );
    let refused = match (a, b) {
        (Ok(_), Err(e)) | (Err(e), Ok(_)) => e,
        other => panic!("not exactly one release: {other:?}"),
    };
    assert!(matches!(
        refused,
        StoreError::Refused(HandoffError::DailyLimit(1))
    ));
}

#[tokio::test]
async fn a_topic_that_does_not_fit_is_refused() {
    let db = TestDb::new().await;
    let store = store(&db);
    for topic in ["  ".to_owned(), "a\0b".to_owned(), "x".repeat(501)] {
        let refused = store
            .assign(ID, &topic, TopicCheck::Clear, EDITOR, &on())
            .await;
        assert!(matches!(refused, Err(StoreError::Topic)));
    }
    assert!(matches!(store.load(ID).await, Err(StoreError::NotFound)));
}
