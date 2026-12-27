// SPDX-License-Identifier: Apache-2.0
//! Agent accounts over HTTP: who may run them, what anyone may read of one,
//! and the mark on what it writes.
#![allow(clippy::expect_used, clippy::unwrap_used, clippy::too_many_lines)]

mod common;

use serde_json::{json, Value};
use vyasa_db::models::Role;
use vyasa_testkit::{TestDb, TestServer};

fn call(
    base: &str,
    cookie: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut request = ureq::request(method, &format!("{base}/api/v1{path}"));
    if let Some(cookie) = cookie {
        request = request.set("cookie", cookie);
    }
    let response = match body {
        Some(body) => request.send_json(body),
        None => request.call(),
    };
    let response = match response {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(ureq::Error::Transport(e)) => panic!("transport {e}"),
    };
    (
        response.status(),
        response.into_json().unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn people_run_agents_and_anyone_reads_the_profile_and_log() {
    let db = TestDb::new().await;
    let admin = common::seed_user(db.pool(), Role::Admin).await;
    let editor = common::seed_user(db.pool(), Role::Editor).await;
    let server = TestServer::start(common::BIN, &db);
    let base = server.base().to_owned();
    let responsible = admin.id.to_string();
    let admin = common::login_cookie(&base, &admin.email, &admin.password);
    let editor = common::login_cookie(&base, &editor.email, &editor.password);

    let new = json!({
        "username": "scout", "role": "editor", "job": "Finds sources.",
        "model": "Example model", "daily_cap_usd": 1.5,
    });
    let (status, _) = call(&base, Some(&editor), "POST", "/agents", Some(new.clone()));
    assert_eq!(status, 403);
    let (status, _) = call(&base, None, "GET", "/agents", None);
    assert_eq!(status, 401);
    let mut as_admin_role = new.clone();
    as_admin_role["role"] = json!("admin");
    let (status, body) = call(&base, Some(&admin), "POST", "/agents", Some(as_admin_role));
    assert!(status == 400 || status == 403, "{status} {body}");

    let (status, agent) = call(&base, Some(&admin), "POST", "/agents", Some(new));
    assert_eq!(status, 201, "{agent}");
    let id = agent["id"].as_str().unwrap().to_owned();
    assert_eq!(agent["enabled"], false);

    // Nobody answers for it yet, so it stays off.
    let switch = format!("/agents/{id}/switch");
    let (status, _) = call(
        &base,
        Some(&admin),
        "PUT",
        &switch,
        Some(json!({ "on": true })),
    );
    assert_eq!(status, 400);
    let (status, body) = call(
        &base,
        Some(&admin),
        "PUT",
        &format!("/agents/{id}"),
        Some(json!({
            "display_name": "Scout", "job": "Finds sources.", "model": "Example model",
            "responsible_user_id": responsible, "daily_cap_usd": 1.5,
        })),
    );
    assert_eq!(status, 200, "{body}");
    let (status, _) = call(
        &base,
        Some(&admin),
        "PUT",
        &switch,
        Some(json!({ "on": true })),
    );
    assert_eq!(status, 204);

    let (status, profile) = call(&base, None, "GET", &format!("/agents/{id}/profile"), None);
    assert_eq!(status, 200, "{profile}");
    assert_eq!(profile["active"], true);
    assert_eq!(profile["model"], "Example model");
    let may_do: Vec<&str> = profile["may_do"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!may_do.is_empty());
    for never in [
        "view_admin",
        "manage_users",
        "manage_options",
        "manage_themes",
        "manage_plugins",
    ] {
        assert!(!may_do.contains(&never), "{may_do:?}");
    }

    // A published post, a draft and a moderated comment in its log.
    let mut posts = Vec::new();
    for (title, status) in [("Seen", "published"), ("Hidden secret", "draft")] {
        let (code, post) = call(
            &base,
            Some(&admin),
            "POST",
            "/posts",
            Some(json!({
                "title": title, "status": status,
                "content": { "schema_version": 1, "blocks": [] },
            })),
        );
        assert_eq!(code, 201, "{post}");
        posts.push(post["id"].as_i64().expect("a numeric post id"));
    }
    let agent_id: i64 = id.parse().unwrap();
    for (n, (kind, item)) in [("post", posts[0]), ("post", posts[1]), ("comment", 9)]
        .into_iter()
        .enumerate()
    {
        sqlx::query(
            "INSERT INTO agent_actions
                 (id, agent_user_id, run_id, tool, call_key, item_kind, item_id, before,
                  after_hash, created_at)
             VALUES ($1, $2, 1, 'tool', $3, $4, $5, $6, 'h', now() + $1 * interval '1 second')",
        )
        .bind(i64::try_from(n).unwrap() + 1)
        .bind(agent_id)
        .bind(format!("call-{n}"))
        .bind(kind)
        .bind(item)
        .bind(json!({ "private": "what it was before" }))
        .execute(db.pool())
        .await
        .unwrap();
    }
    let (status, log) = call(&base, None, "GET", &format!("/agents/{id}/log"), None);
    assert_eq!(status, 200, "{log}");
    let lines = log.as_array().unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["action"], "moderated a comment");
    assert!(lines[0]["link"].is_null());
    assert!(lines[1]["link"].is_null(), "a draft is not linked: {log}");
    assert!(lines[2]["link"].as_str().unwrap().contains("seen"), "{log}");
    let text = log.to_string();
    for private in ["what it was before", "Hidden secret", "call-", "\"tool\""] {
        assert!(!text.contains(private), "{private} in {text}");
    }

    // Its name is marked in GraphQL too.
    sqlx::query("UPDATE posts SET author_id = $1 WHERE id = $2")
        .bind(agent_id)
        .bind(posts[0])
        .execute(db.pool())
        .await
        .unwrap();
    let query = json!({ "query": "{ postBySlug(postType: \"post\", slug: \"seen\") { author { displayName } } }" });
    let graphql: Value = ureq::post(&format!("{base}/api/graphql"))
        .set("cookie", &admin)
        .send_json(query)
        .unwrap()
        .into_json()
        .unwrap();
    assert!(
        graphql.to_string().contains("Scout (AI agent)"),
        "{graphql}"
    );

    // Its address is not for a person to move elsewhere.
    let (status, body) = call(
        &base,
        Some(&admin),
        "PATCH",
        &format!("/users/{id}"),
        Some(json!({ "email": "mine@example.com" })),
    );
    assert_eq!(status, 400, "{body}");

    // With nobody answering for it, the profile says it is not active.
    sqlx::query("UPDATE users SET suspended_at = now() WHERE id = $1")
        .bind(responsible.parse::<i64>().unwrap())
        .execute(db.pool())
        .await
        .unwrap();
    let (status, profile) = call(&base, None, "GET", &format!("/agents/{id}/profile"), None);
    assert_eq!(status, 200, "{profile}");
    assert_eq!(profile["active"], false);

    // A person is not an agent.
    let (status, _) = call(
        &base,
        None,
        "GET",
        &format!("/agents/{responsible}/log"),
        None,
    );
    assert_eq!(status, 404);
}
