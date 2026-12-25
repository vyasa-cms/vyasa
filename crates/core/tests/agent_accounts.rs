// SPDX-License-Identifier: Apache-2.0
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! What an agent account can never do: sign in, hold a password or an API
//! key that works, run the site, or be switched on with nobody responsible.

use vyasa_core::agents::{AgentSwitch, StopReason};
use vyasa_core::user::{password, rbac};
use vyasa_core::{AuthService, Capability};
use vyasa_db::repo::{
    api_keys::ApiKeysRepo, comments::CommentsRepo, sessions::SessionsRepo, users::UsersRepo,
};
use vyasa_testkit::TestDb;

const PASSWORD: &str = "correct horse battery staple";

/// A person (1) and an agent (2) that person answers for. Both rows carry a
/// confirmed address and a password, so only the account kind separates them.
async fn seed(db: &TestDb) {
    let hash = password::hash_password(PASSWORD).unwrap();
    for (id, name, role, kind) in [(1, "p", "admin", "person"), (2, "a", "editor", "agent")] {
        sqlx::query(
            "INSERT INTO users (id, email, username, display_name, role, account_kind,
                                password_hash, email_verified_at)
             VALUES ($1, $2, $3, $3, $4, $5, $6, now())",
        )
        .bind(id)
        .bind(format!("{name}@x.test"))
        .bind(name)
        .bind(role)
        .bind(kind)
        .bind(&hash)
        .execute(db.pool())
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO agent_accounts (user_id, responsible_user_id) VALUES (2, 1)")
        .execute(db.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn an_agent_never_signs_in_or_uses_a_credential() {
    let db = TestDb::new().await;
    seed(&db).await;
    let auth = AuthService::new(
        UsersRepo::new(db.pool().clone()),
        SessionsRepo::new(db.pool().clone()),
    );
    auth.login("p@x.test", PASSWORD, None, None).await.unwrap();
    assert!(auth.login("a@x.test", PASSWORD, None, None).await.is_err());

    // A session or a key that exists anyway is refused when used.
    let person = auth.login("p@x.test", PASSWORD, None, None).await.unwrap();
    sqlx::query("UPDATE sessions SET user_id = 2")
        .execute(db.pool())
        .await
        .unwrap();
    assert!(auth.resolve(&person.token).await.is_err());

    let keys = ApiKeysRepo::new(db.pool().clone());
    keys.insert(1, 2, "k", "hash-of-agent-key", &serde_json::json!([]))
        .await
        .unwrap();
    assert!(keys.resolve("hash-of-agent-key").await.is_err());
}

#[tokio::test]
async fn an_agent_gets_no_password() {
    let db = TestDb::new().await;
    seed(&db).await;
    let users = UsersRepo::new(db.pool().clone());
    let stored = || async {
        sqlx::query_scalar::<_, String>("SELECT password_hash FROM users WHERE id = 2")
            .fetch_one(db.pool())
            .await
            .unwrap()
    };
    let before = stored().await;

    let _ = users.set_password(2, "new-hash").await;
    users.create_reset_token(2, "token-hash").await.unwrap();
    assert!(users
        .reset_password_with_token("token-hash", "new-hash")
        .await
        .is_err());
    assert_eq!(stored().await, before);
}

#[tokio::test]
async fn an_agent_has_no_admin_user_or_option_rights() {
    let db = TestDb::new().await;
    seed(&db).await;
    let users = UsersRepo::new(db.pool().clone());
    // A custom role that grants everything.
    let mut agent = users.get_by_email("a@x.test").await.unwrap();
    agent.custom_role = Some("all".into());
    agent.custom_role_caps = Some(
        [
            "view_admin",
            "manage_users",
            "manage_options",
            "manage_themes",
            "manage_plugins",
            "edit_posts",
        ]
        .map(String::from)
        .to_vec(),
    );
    assert_eq!(rbac::effective_caps(&agent), vec![Capability::EditPosts]);

    // And it cannot be made an administrator.
    assert!(users
        .set_role_keeping_an_admin(2, vyasa_db::models::Role::Admin)
        .await
        .is_err());
}

#[tokio::test]
async fn an_agent_is_switched_on_only_with_a_person_responsible() {
    let db = TestDb::new().await;
    seed(&db).await;
    let switch = AgentSwitch::new(db.pool().clone());

    assert_eq!(switch.set(2, true).await.unwrap(), None);
    assert_eq!(
        switch.set(1, true).await.unwrap(),
        Some(StopReason::NotAnAgent)
    );

    sqlx::query("UPDATE agent_accounts SET responsible_user_id = NULL, enabled = false")
        .execute(db.pool())
        .await
        .unwrap();
    assert_eq!(
        switch.set(2, true).await.unwrap(),
        Some(StopReason::NoResponsiblePerson)
    );
    // Off always works.
    assert_eq!(switch.set(2, false).await.unwrap(), None);
}

#[tokio::test]
async fn an_agent_is_marked_wherever_it_is_named() {
    let db = TestDb::new().await;
    seed(&db).await;
    let names = UsersRepo::new(db.pool().clone())
        .display_names(&[1, 2])
        .await
        .unwrap();
    assert_eq!(names[&1], "p");
    assert_eq!(names[&2], "a (AI agent)");

    sqlx::query(
        "INSERT INTO posts (id, slug, title, author_id, status) VALUES (1, 's', 't', 1, 'published')",
    )
    .execute(db.pool())
    .await
    .unwrap();
    for (id, user, name) in [(1, 1, "p"), (2, 2, "a")] {
        sqlx::query(
            "INSERT INTO comments (id, post_id, author_user_id, author_name, author_email,
                                   content, status, created_at)
             VALUES ($1, 1, $2, $3, 'c@x.test', 'hi', 'approved', now() + $1 * interval '1 second')",
        )
        .bind(id)
        .bind(user)
        .bind(name)
        .execute(db.pool())
        .await
        .unwrap();
    }
    let thread = CommentsRepo::new(db.pool().clone())
        .list_approved_threaded(1)
        .await
        .unwrap();
    let shown: Vec<&str> = thread.iter().map(|c| c.author_name.as_str()).collect();
    assert_eq!(shown, ["p", "a (AI agent)"]);

    // Deleting the account leaves the label on what it wrote.
    sqlx::query("DELETE FROM users WHERE id = 2")
        .execute(db.pool())
        .await
        .unwrap();
    let thread = CommentsRepo::new(db.pool().clone())
        .list_approved_threaded(1)
        .await
        .unwrap();
    let shown: Vec<&str> = thread.iter().map(|c| c.author_name.as_str()).collect();
    assert_eq!(shown, ["p", "a (AI agent)"]);
}
