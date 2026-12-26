// SPDX-License-Identifier: Apache-2.0
//! A person reads what agents did and takes it back, under the rights the
//! same change would need by hand.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use serde_json::Value;
use vyasa_common::AppError;
use vyasa_core::agents::{Action, AgentActions, Comment, Post, PostTerms, Term, Tx, Write};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

fn call(base: &str, cookie: Option<&str>, method: &str, path: &str) -> (u16, Value) {
    let mut request = ureq::request(method, &format!("{base}/api/v1{path}"));
    if let Some(cookie) = cookie {
        request = request.set("cookie", cookie);
    }
    let response = match request.call() {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    };
    (
        response.status(),
        response.into_json().unwrap_or(Value::Null),
    )
}

fn sql(id: i64, statement: String) -> impl for<'t> FnOnce(&'t mut Tx) -> Write<'t> + Send {
    move |tx| {
        Box::pin(async move {
            sqlx::query(sqlx::AssertSqlSafe(statement))
                .execute(&mut **tx)
                .await
                .map_err(|e| AppError::db(e.to_string()))?;
            Ok(id)
        })
    }
}

fn action(key: &'static str) -> Action<'static> {
    Action {
        agent_user_id: 2,
        run_id: 7,
        tool: "content.edit",
        call_key: key,
    }
}

#[tokio::test]
async fn a_person_reads_and_undoes_what_an_agent_did() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let contributor = common::seed_user(db.pool(), Role::Contributor).await;
    let subscriber = common::seed_user(db.pool(), Role::Subscriber).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base().to_owned();

    for statement in [
        "INSERT INTO users (id, username, email, password_hash, display_name, role, account_kind)
         VALUES (2, 'scout', 'scout@agents.invalid', 'x', 'Scout', 'editor', 'agent')"
            .to_owned(),
        format!(
            "INSERT INTO agent_accounts (user_id, responsible_user_id, enabled) VALUES (2, {}, true)",
            admin.id
        ),
        "INSERT INTO agent_runs (id, agent_user_id) VALUES (7, 2)".to_owned(),
        format!(
            "INSERT INTO posts (id, type, status, slug, title, content, author_id, excerpt)
             VALUES (10, 'post', 'draft', 'one', 'One', '[]', {0}, ''),
                    (11, 'post', 'published', 'two', 'Two', '[]', {1}, '')",
            admin.id, contributor.id
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(db.pool())
            .await
            .unwrap();
    }

    let actions = AgentActions::new(db.pool().clone());
    let retitled = actions
        .apply::<Post, _>(
            action("a"),
            Some(10),
            sql(10, "UPDATE posts SET title = 'One!' WHERE id = 10".into()),
        )
        .await
        .unwrap();
    let trashed = actions
        .apply::<Post, _>(
            action("b"),
            Some(11),
            sql(11, "UPDATE posts SET status = 'trash' WHERE id = 11".into()),
        )
        .await
        .unwrap();
    let term = actions
        .apply::<Term, _>(
            action("c"),
            None,
            sql(
                20,
                "INSERT INTO terms (id, taxonomy, slug, name) VALUES (20, 'tag', 'new', 'New')"
                    .into(),
            ),
        )
        .await
        .unwrap();

    let admin = common::login_cookie(&base, &admin.email, &admin.password);
    let contributor = common::login_cookie(&base, &contributor.email, &contributor.password);
    let subscriber = common::login_cookie(&base, &subscriber.email, &subscriber.password);

    let (status, _) = call(&base, None, "GET", "/agent-actions");
    assert_eq!(status, 401);
    let (status, _) = call(&base, Some(&subscriber), "GET", "/agent-actions");
    assert_eq!(status, 403);

    // Newest first, without the item's earlier text.
    let (status, list) = call(&base, Some(&admin), "GET", "/agent-actions");
    assert_eq!(status, 200, "{list}");
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [term.id, trashed.id, retitled.id].map(|id| id.to_string())
    );
    assert_eq!(list[2]["agent_name"], "Scout");
    assert_eq!(list[2]["item_id"], "10");
    assert_eq!(list[2]["undoable"], true);
    assert!(list[2].get("before").is_none());

    // A contributor is not shown the term, or what was done to others' posts.
    let (status, list) = call(&base, Some(&contributor), "GET", "/agent-actions");
    assert_eq!(status, 200, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list[0]["id"], trashed.id.to_string());

    let undo = |id: i64| format!("/agent-actions/{id}/undo");
    // Another's entry, then a term: neither is theirs to change.
    let (status, _) = call(&base, Some(&contributor), "POST", &undo(retitled.id));
    assert_eq!(status, 403);
    let (status, _) = call(&base, Some(&contributor), "POST", &undo(term.id));
    assert_eq!(status, 403);
    // Their own entry, but taking it back would publish.
    let (status, _) = call(&base, Some(&contributor), "POST", &undo(trashed.id));
    assert_eq!(status, 403);

    for id in [retitled.id, trashed.id, term.id] {
        let (status, body) = call(&base, Some(&admin), "POST", &undo(id));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["undoable"], false);
        assert!(body["undone_at"].is_string());
    }
    let restored: (String, String, i64) = sqlx::query_as(
        "SELECT (SELECT title FROM posts WHERE id = 10), \
                (SELECT status FROM posts WHERE id = 11), \
                (SELECT count(*) FROM terms WHERE id = 20)",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(restored, ("One".into(), "published".into(), 0));

    let (status, body) = call(&base, Some(&admin), "POST", &undo(retitled.id));
    assert_eq!(status, 409, "{body}");
    let (status, _) = call(&base, Some(&admin), "POST", &undo(999));
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_synced_entry_keeps_its_terms() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base().to_owned();

    for statement in [
        "INSERT INTO users (id, username, email, password_hash, display_name, role, account_kind)
         VALUES (2, 'scout', 'scout@agents.invalid', 'x', 'Scout', 'editor', 'agent')"
            .to_owned(),
        format!(
            "INSERT INTO agent_accounts (user_id, responsible_user_id, enabled) VALUES (2, {}, true)",
            admin.id
        ),
        "INSERT INTO agent_runs (id, agent_user_id) VALUES (7, 2)".to_owned(),
        format!(
            "INSERT INTO posts (id, type, status, slug, title, content, author_id, excerpt)
             VALUES (10, 'post', 'draft', 'one', 'One', '[]', {}, '')",
            admin.id
        ),
        "INSERT INTO terms (id, taxonomy, slug, name) VALUES (20, 'tag', 'new', 'New')".to_owned(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(db.pool())
            .await
            .unwrap();
    }

    let tagged = AgentActions::new(db.pool().clone())
        .apply::<PostTerms, _>(
            action("a"),
            Some(10),
            sql(
                10,
                "INSERT INTO term_relationships (post_id, term_id) VALUES (10, 20)".into(),
            ),
        )
        .await
        .unwrap();

    // A plugin takes the entry over after the agent tagged it.
    for statement in [
        "INSERT INTO plugins (id, name, version, wasm_sha256) VALUES (30, 'feed', '1.0.0', 'x')",
        "INSERT INTO managed_entries (post_id, plugin_id, ext_key, source_hash, edit_url)
         VALUES (10, 30, 'one', 'h', '')",
    ] {
        sqlx::query(statement).execute(db.pool()).await.unwrap();
    }

    let admin = common::login_cookie(&base, &admin.email, &admin.password);
    let undo = format!("/agent-actions/{}/undo", tagged.id);
    let (status, body) = call(&base, Some(&admin), "POST", &undo);
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("synced"), "{body}");

    // Nor by hand.
    let response = ureq::post(&format!("{base}/api/v1/posts/10/terms"))
        .set("cookie", &admin)
        .send_json(serde_json::json!({ "term_ids": [] }));
    let Err(ureq::Error::Status(409, refused)) = response else {
        panic!("{response:?}");
    };
    let message = refused.into_string().unwrap();
    assert!(message.contains("synced"), "{message}");

    // Nor in a batch, which reports the refusal against the entry.
    for action in ["draft", "add_terms"] {
        let body: serde_json::Value = ureq::post(&format!("{base}/api/v1/posts/batch"))
            .set("cookie", &admin)
            .send_json(serde_json::json!({ "ids": [10], "action": action, "term_ids": [20] }))
            .unwrap()
            .into_json()
            .unwrap();
        assert!(body["failed"].to_string().contains("synced"), "{body}");
    }

    // Nor over GraphQL.
    for query in [
        "mutation { publishPost(id: 10) { id } }",
        r#"mutation { updatePost(id: 10, input: { title: "x" }) { id } }"#,
    ] {
        let body: serde_json::Value = ureq::post(&format!("{base}/api/graphql"))
            .set("cookie", &admin)
            .send_json(serde_json::json!({ "query": query }))
            .unwrap()
            .into_json()
            .unwrap();
        assert!(body["errors"].to_string().contains("synced"), "{body}");
    }

    let kept: i64 =
        sqlx::query_scalar("SELECT count(*) FROM term_relationships WHERE post_id = 10")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(kept, 1);
}

#[tokio::test]
async fn comment_and_term_undo_and_the_refusals_for_changed_and_old_actions() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base().to_owned();
    let run = async |statement: String| {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(db.pool())
            .await
            .unwrap();
    };

    for statement in [
        "INSERT INTO users (id, username, email, password_hash, display_name, role, account_kind)
         VALUES (2, 'scout', 'scout@agents.invalid', 'x', 'Scout', 'editor', 'agent')"
            .to_owned(),
        format!(
            "INSERT INTO agent_accounts (user_id, responsible_user_id, enabled) VALUES (2, {}, true)",
            admin.id
        ),
        "INSERT INTO agent_runs (id, agent_user_id) VALUES (7, 2)".to_owned(),
        format!(
            "INSERT INTO posts (id, type, status, slug, title, content, author_id, excerpt)
             VALUES (10, 'post', 'draft', 'one', 'One', '[]', {}, '')",
            admin.id
        ),
        "INSERT INTO terms (id, taxonomy, slug, name) VALUES (20, 'tag', 'new', 'New')".to_owned(),
        "INSERT INTO comments (id, post_id, author_name, author_email, content, status)
         VALUES (40, 10, 'n', 'n@example.com', 'b', 'pending')"
            .to_owned(),
    ] {
        run(statement).await;
    }

    let actions = AgentActions::new(db.pool().clone());
    let tag = "INSERT INTO term_relationships (post_id, term_id) VALUES (10, 20)";
    let spam = "UPDATE comments SET status = 'spam' WHERE id = 40";
    let tagged = actions
        .apply::<PostTerms, _>(action("a"), Some(10), sql(10, tag.into()))
        .await
        .unwrap();
    let marked = actions
        .apply::<Comment, _>(action("b"), Some(40), sql(40, spam.into()))
        .await
        .unwrap();

    let admin = common::login_cookie(&base, &admin.email, &admin.password);
    let undo = |id: i64| {
        call(
            &base,
            Some(&admin),
            "POST",
            &format!("/agent-actions/{id}/undo"),
        )
    };
    let status_of = async || -> String {
        sqlx::query_scalar("SELECT status FROM comments WHERE id = 40")
            .fetch_one(db.pool())
            .await
            .unwrap()
    };

    let (status, body) = undo(tagged.id);
    assert_eq!(status, 200, "{body}");
    let links: i64 =
        sqlx::query_scalar("SELECT count(*) FROM term_relationships WHERE post_id = 10")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert_eq!(links, 0);
    let (status, body) = undo(marked.id);
    assert_eq!(status, 200, "{body}");
    assert_eq!(status_of().await, "pending");

    // A person's later change is not overwritten.
    let changed = actions
        .apply::<Comment, _>(action("c"), Some(40), sql(40, spam.into()))
        .await
        .unwrap();
    run("UPDATE comments SET status = 'approved' WHERE id = 40".into()).await;
    let (status, body) = undo(changed.id);
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("has changed"), "{body}");
    assert_eq!(status_of().await, "approved");

    // Pending first, so an undo that wrongly ran would show.
    run("UPDATE comments SET status = 'pending' WHERE id = 40".into()).await;
    let old = actions
        .apply::<Comment, _>(action("d"), Some(40), sql(40, spam.into()))
        .await
        .unwrap();
    run(format!(
        "UPDATE agent_actions SET created_at = now() - interval '92 days' WHERE id = {}",
        old.id
    ))
    .await;
    let (status, body) = undo(old.id);
    assert_eq!(status, 409, "{body}");
    assert!(body.to_string().contains("too old"), "{body}");
    assert_eq!(status_of().await, "spam");
}
