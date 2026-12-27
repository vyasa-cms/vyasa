//! The agent action log and undo, on a real database.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::json;
use vyasa_common::AppError;
use vyasa_core::agents::{
    Action, AgentActions, Comment, Post, PostTerms, Term, Tx, Undo, UndoRefusal, Write,
};
use vyasa_db::repo::agent_actions::AgentActionRow;
use vyasa_db::repo::{TermUpdate, TermsRepo};
use vyasa_testkit::TestDb;

const AGENT: i64 = 2;
const PERSON: i64 = 1;

struct Site {
    db: TestDb,
    actions: AgentActions,
}

impl Site {
    async fn new() -> Self {
        let db = TestDb::new().await;
        for sql in [
            "INSERT INTO users (id, email, username, display_name, role, account_kind) VALUES \
             (1, 'p@example.com', 'person', 'Person', 'admin', 'person'), \
             (2, 'a@example.com', 'agent', 'Agent', 'author', 'agent')",
            "INSERT INTO agent_accounts (user_id, responsible_user_id, enabled) VALUES (2, 1, true)",
            "INSERT INTO agent_runs (id, agent_user_id) VALUES (7, 2)",
            "INSERT INTO posts (id, type, status, slug, title, content, author_id, excerpt) \
             VALUES (10, 'post', 'draft', 'one', 'One', '{}', 1, 'short')",
        ] {
            sqlx::query(sql).execute(db.pool()).await.expect("seed");
        }
        let actions = AgentActions::new(db.pool().clone());
        Self { db, actions }
    }

    async fn text(&self, sql: &'static str) -> String {
        sqlx::query_scalar(sql)
            .fetch_one(self.db.pool())
            .await
            .expect("query")
    }

    async fn run(&self, sql: &'static str) {
        sqlx::query(sql)
            .execute(self.db.pool())
            .await
            .expect("statement");
    }

    async fn retitle(&self, key: &str) -> Result<AgentActionRow, AppError> {
        self.actions
            .apply::<Post, _>(
                call(key),
                Some(10),
                sql(
                    10,
                    "UPDATE posts SET title = title || '!', excerpt = NULL WHERE id = 10",
                ),
            )
            .await
    }

    async fn undo(&self, id: i64) -> Undo {
        self.actions.undo(id, PERSON, "").await.expect("undo")
    }
}

fn call(key: &str) -> Action<'_> {
    Action {
        agent_user_id: AGENT,
        run_id: 7,
        tool: "test",
        call_key: key,
    }
}

fn sql(id: i64, statement: &'static str) -> impl for<'t> FnOnce(&'t mut Tx) -> Write<'t> + Send {
    move |tx| {
        Box::pin(async move {
            sqlx::query(statement)
                .execute(&mut **tx)
                .await
                .map_err(|e| AppError::db(e.to_string()))?;
            Ok(id)
        })
    }
}

fn refused(answer: &Undo) -> Option<UndoRefusal> {
    match answer {
        Undo::Done(_) => None,
        Undo::Refused(why) => Some(*why),
    }
}

#[tokio::test]
async fn a_retried_call_writes_once() {
    let site = Site::new().await;
    let first = site.retitle("a").await.expect("first");
    let second = site.retitle("a").await.expect("second");
    assert_eq!(first.id, second.id);
    assert_eq!(
        site.text("SELECT title FROM posts WHERE id = 10").await,
        "One!"
    );
}

#[tokio::test]
async fn a_failed_write_leaves_nothing() {
    let site = Site::new().await;
    let failed = site
        .actions
        .apply::<Post, _>(call("a"), Some(10), |tx| {
            Box::pin(async move {
                sqlx::query("UPDATE posts SET title = 'gone' WHERE id = 10")
                    .execute(&mut **tx)
                    .await
                    .map_err(|e| AppError::db(e.to_string()))?;
                Err(AppError::validation("no"))
            })
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(
        site.text("SELECT title FROM posts WHERE id = 10").await,
        "One"
    );
    assert_eq!(
        site.text("SELECT count(*)::text FROM agent_actions").await,
        "0"
    );
}

#[tokio::test]
async fn an_agent_switched_off_writes_nothing_more() {
    let site = Site::new().await;
    site.retitle("a").await.expect("apply");
    site.run("UPDATE agent_accounts SET enabled = false").await;
    assert!(site.retitle("b").await.is_err());
    // A retry of a write that already ran still gets its row.
    site.retitle("a").await.expect("replay");
    site.run("UPDATE agent_accounts SET enabled = true").await;
    site.run("INSERT INTO options (key, value) VALUES ('agents_global_paused', 'true')")
        .await;
    assert!(site.retitle("b").await.is_err());
}

#[tokio::test]
async fn undo_puts_the_post_back_once_with_a_revision_and_an_audit_entry() {
    let site = Site::new().await;
    let row = site.retitle("a").await.expect("apply");
    assert!(matches!(site.undo(row.id).await, Undo::Done(_)));
    assert_eq!(
        site.text("SELECT title || '/' || excerpt FROM posts WHERE id = 10")
            .await,
        "One/short"
    );
    assert_eq!(
        site.text("SELECT author_id::text FROM post_revisions WHERE post_id = 10")
            .await,
        "1"
    );
    assert_eq!(
        site.text("SELECT action FROM audit_log").await,
        "agent.undo"
    );
    assert_eq!(
        refused(&site.undo(row.id).await),
        Some(UndoRefusal::AlreadyUndone)
    );
}

#[tokio::test]
async fn undo_refuses_what_it_would_overwrite_or_cannot_reach() {
    let site = Site::new().await;
    let first = site.retitle("a").await.expect("first");
    let second = site.retitle("b").await.expect("second");
    // Newest first.
    assert_eq!(
        refused(&site.undo(first.id).await),
        Some(UndoRefusal::Changed)
    );
    let by_agent = site.actions.undo(second.id, AGENT, "").await.expect("undo");
    assert_eq!(refused(&by_agent), Some(UndoRefusal::NotAPerson));
    assert_eq!(refused(&site.undo(second.id).await), None);
    assert_eq!(refused(&site.undo(first.id).await), None);
    assert_eq!(
        site.text("SELECT title FROM posts WHERE id = 10").await,
        "One"
    );

    let old = site.retitle("c").await.expect("third");
    site.run("UPDATE agent_actions SET created_at = now() - interval '92 days'")
        .await;
    assert_eq!(
        refused(&site.undo(old.id).await),
        Some(UndoRefusal::Expired)
    );
    let cleared = vyasa_db::repo::agent_actions::clear_expired_before(site.db.pool())
        .await
        .expect("sweep");
    assert!(cleared > 0);
    assert_eq!(
        site.text("SELECT count(*)::text FROM agent_actions WHERE before IS NOT NULL")
            .await,
        "0"
    );

    let gone = site.retitle("d").await.expect("fourth");
    site.run("DELETE FROM posts WHERE id = 10").await;
    assert_eq!(refused(&site.undo(gone.id).await), Some(UndoRefusal::Gone));
}

#[tokio::test]
async fn undoing_a_creation_trashes_the_post() {
    let site = Site::new().await;
    let row = site
        .actions
        .apply::<Post, _>(
            call("a"),
            None,
            sql(
                11,
                "INSERT INTO posts (id, type, status, slug, title, content, author_id) \
                 VALUES (11, 'post', 'draft', 'two', 'Two', '{}', 2)",
            ),
        )
        .await
        .expect("apply");
    assert_eq!(refused(&site.undo(row.id).await), None);
    assert_eq!(
        site.text("SELECT status FROM posts WHERE id = 11").await,
        "trash"
    );
}

#[tokio::test]
async fn a_page_slug_goes_back_with_the_pages_below_it() {
    let site = Site::new().await;
    site.run(
        "INSERT INTO posts (id, type, status, slug, title, content, author_id, path, parent_id) \
         VALUES (20, 'page', 'draft', 'a', 'A', '{}', 1, 'a', NULL), \
                (21, 'page', 'draft', 'b', 'B', '{}', 1, 'a/b', 20)",
    )
    .await;
    let row = site
        .actions
        .apply::<Post, _>(
            call("a"),
            Some(20),
            sql(
                20,
                "UPDATE posts SET slug = 'z', path = CASE id WHEN 20 THEN 'z' ELSE 'z/b' END \
                 WHERE id IN (20, 21)",
            ),
        )
        .await
        .expect("apply");
    assert_eq!(refused(&site.undo(row.id).await), None);
    assert_eq!(
        site.text("SELECT path FROM posts WHERE id = 21").await,
        "a/b"
    );
}

#[tokio::test]
async fn terms_of_a_post_go_back_and_a_used_new_term_stays() {
    let site = Site::new().await;
    let term = site
        .actions
        .apply::<Term, _>(
            call("term"),
            None,
            sql(
                30,
                "INSERT INTO terms (id, taxonomy, name, slug) VALUES (30, 'tag', 'T', 't')",
            ),
        )
        .await
        .expect("term");
    let tagged = site
        .actions
        .apply::<PostTerms, _>(
            call("tag"),
            Some(10),
            sql(
                10,
                "INSERT INTO term_relationships (post_id, term_id) VALUES (10, 30)",
            ),
        )
        .await
        .expect("tag");
    assert_eq!(refused(&site.undo(term.id).await), Some(UndoRefusal::InUse));
    assert_eq!(refused(&site.undo(tagged.id).await), None);
    site.run(
        "INSERT INTO terms (id, taxonomy, name, slug, parent_id) \
         VALUES (31, 'tag', 'Child', 'child', 30)",
    )
    .await;
    assert_eq!(refused(&site.undo(term.id).await), Some(UndoRefusal::InUse));
    site.run("DELETE FROM terms WHERE id = 31").await;
    assert_eq!(refused(&site.undo(term.id).await), None);
    assert_eq!(
        site.text("SELECT count(*)::text FROM terms WHERE id = 30")
            .await,
        "0"
    );
}

#[tokio::test]
async fn a_comment_gets_its_status_back() {
    let site = Site::new().await;
    site.run(
        "INSERT INTO comments (id, post_id, author_name, author_email, content, status) \
         VALUES (40, 10, 'n', 'n@example.com', 'b', 'pending')",
    )
    .await;
    let row = site
        .actions
        .apply::<Comment, _>(
            call("a"),
            Some(40),
            sql(40, "UPDATE comments SET status = 'spam' WHERE id = 40"),
        )
        .await
        .expect("apply");
    assert_eq!(row.before, Some(json!({ "status": "pending" })));
    assert_eq!(refused(&site.undo(row.id).await), None);
    assert_eq!(
        site.text("SELECT status FROM comments WHERE id = 40").await,
        "pending"
    );
}

/// Returns once another session of this database waits for a lock.
async fn someone_waits(db: &TestDb) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(db.pool())
        .await
        .expect("activity");
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("nothing waited");
}

#[tokio::test]
async fn undo_of_a_reparent_does_not_deadlock_with_a_term_update() {
    let site = Site::new().await;
    site.run(
        "INSERT INTO terms (id, taxonomy, name, slug) VALUES \
         (10, 'category', 'P', 'p'), (20, 'category', 'C', 'c')",
    )
    .await;
    site.run("UPDATE terms SET parent_id = 10 WHERE id = 20")
        .await;
    let moved = site
        .actions
        .apply::<Term, _>(
            call("move"),
            Some(20),
            sql(20, "UPDATE terms SET parent_id = NULL WHERE id = 20"),
        )
        .await
        .expect("move");

    // An update of the two terms, which locks in id order.
    let mut update = site.db.pool().begin().await.expect("tx");
    sqlx::query("SELECT id FROM terms WHERE id = 10 FOR UPDATE")
        .execute(&mut *update)
        .await
        .expect("parent lock");
    let actions = site.actions.clone();
    let undo = tokio::spawn(async move { actions.undo(moved.id, PERSON, "").await });
    someone_waits(&site.db).await;
    sqlx::query("SELECT id FROM terms WHERE id = 20 FOR UPDATE")
        .execute(&mut *update)
        .await
        .expect("child lock");
    update.commit().await.expect("commit");
    let answer = undo.await.expect("join").expect("undo");
    assert_eq!(refused(&answer), None);
}

#[tokio::test]
async fn undo_of_post_terms_gives_up_when_a_merge_lands_while_it_waits() {
    let site = Site::new().await;
    site.run(
        "INSERT INTO terms (id, taxonomy, name, slug) VALUES \
         (30, 'tag', 'A', 'a'), (31, 'tag', 'B', 'b')",
    )
    .await;
    let tagged = site
        .actions
        .apply::<PostTerms, _>(
            call("tag"),
            Some(10),
            sql(
                10,
                "INSERT INTO term_relationships (post_id, term_id) VALUES (10, 31)",
            ),
        )
        .await
        .expect("tag");
    // The post is on A when the undo starts and on B, what the action left,
    // once the merge of A into B commits.
    site.run("UPDATE term_relationships SET term_id = 30 WHERE post_id = 10")
        .await;
    let mut merge = site.db.pool().begin().await.expect("tx");
    for statement in [
        "SELECT id FROM terms WHERE id IN (30, 31) ORDER BY id FOR UPDATE",
        "UPDATE term_relationships SET term_id = 31 WHERE term_id = 30",
        "DELETE FROM terms WHERE id = 30",
    ] {
        sqlx::query(statement)
            .execute(&mut *merge)
            .await
            .expect("merge");
    }
    let actions = site.actions.clone();
    let undo = tokio::spawn(async move { actions.undo(tagged.id, PERSON, "").await });
    someone_waits(&site.db).await;
    merge.commit().await.expect("commit");
    let answer = undo.await.expect("join");
    assert!(
        matches!(answer, Err(AppError::Conflict { .. })),
        "{answer:?}"
    );
    // Nothing moved, so trying again works.
    assert_eq!(refused(&site.undo(tagged.id).await), None);
}

/// The lock a writer of the term tree takes, held by the caller's transaction.
const TREE_LOCK: &str = "SELECT pg_advisory_xact_lock(hashtextextended('vyasa.term_hierarchy', 0))";

#[tokio::test]
async fn undo_of_a_reparent_sees_a_move_made_while_it_waits() {
    let site = Site::new().await;
    site.run(
        "INSERT INTO terms (id, taxonomy, name, slug) VALUES \
         (10, 'category', 'A', 'a'), (11, 'category', 'B', 'b'), \
         (12, 'category', 'C', 'c'), (13, 'category', 'D', 'd')",
    )
    .await;
    site.run(
        "UPDATE terms SET parent_id = CASE id WHEN 10 THEN 11 WHEN 11 THEN 12 ELSE 10 END \
         WHERE id IN (10, 11, 13)",
    )
    .await;
    let moved = site
        .actions
        .apply::<Term, _>(
            call("move"),
            Some(10),
            sql(10, "UPDATE terms SET parent_id = NULL WHERE id = 10"),
        )
        .await
        .expect("move");

    // C goes under D, touching neither term the undo locks.
    let mut update = site.db.pool().begin().await.expect("tx");
    for statement in [TREE_LOCK, "UPDATE terms SET parent_id = 13 WHERE id = 12"] {
        sqlx::query(statement)
            .execute(&mut *update)
            .await
            .expect("update");
    }
    let actions = site.actions.clone();
    let undo = tokio::spawn(async move { actions.undo(moved.id, PERSON, "").await });
    someone_waits(&site.db).await;
    update.commit().await.expect("commit");
    let answer = undo.await.expect("join");
    assert!(
        matches!(answer, Err(AppError::Conflict { .. })),
        "{answer:?}"
    );
}

#[tokio::test]
async fn a_reparent_and_a_merge_wait_for_the_term_tree() {
    let site = Site::new().await;
    site.run(
        "INSERT INTO terms (id, taxonomy, name, slug) VALUES \
         (10, 'category', 'A', 'a'), (11, 'category', 'B', 'b'), \
         (12, 'category', 'C', 'c')",
    )
    .await;
    let mut holder = site.db.pool().begin().await.expect("tx");
    sqlx::query(TREE_LOCK)
        .execute(&mut *holder)
        .await
        .expect("tree lock");

    let terms = TermsRepo::new(site.db.pool().clone());
    let update = TermUpdate {
        name: None,
        slug: None,
        meta: None,
    };
    let reparent = terms.update_with_parent(10, &update, Some(Some(11)));
    let merge = terms.merge(12, 11);
    let release = async {
        for _ in 0..500 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event = 'advisory'",
            )
            .fetch_one(site.db.pool())
            .await
            .expect("activity");
            if waiting == 2 {
                holder.commit().await.expect("commit");
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("both should wait");
    };
    let (reparent, merge, ()) = tokio::join!(reparent, merge, release);
    reparent.expect("reparent");
    merge.expect("merge");
}

#[tokio::test]
async fn an_agent_tagging_a_post_does_not_wait_for_a_term_delete() {
    let site = Site::new().await;
    site.run("INSERT INTO terms (id, taxonomy, name, slug) VALUES (31, 'tag', 'B', 'b')")
        .await;
    // A delete holds this while it then waits for the write's key share.
    let mut delete = site.db.pool().begin().await.expect("tx");
    sqlx::query("SELECT id FROM terms WHERE id = 31 FOR NO KEY UPDATE")
        .execute(&mut *delete)
        .await
        .expect("term lock");
    let applied = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        site.actions.apply::<PostTerms, _>(
            call("tag"),
            Some(10),
            sql(
                10,
                "INSERT INTO term_relationships (post_id, term_id) VALUES (10, 31)",
            ),
        ),
    )
    .await;
    delete.rollback().await.expect("rollback");
    applied.expect("no wait").expect("tag");
}
