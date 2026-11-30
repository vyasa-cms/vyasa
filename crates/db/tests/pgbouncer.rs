//! A pool behind PgBouncer in transaction mode (Neon's pooled endpoint is
//! one), which refuses the `statement_timeout` startup parameter.
//!
//! CI runs a PgBouncer in front of its Postgres and sets
//! `VYASA_TEST_PGBOUNCER_URL`; without it this test has nothing to connect
//! to and says so, and fails under CI (where the URL must be set).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use vyasa_common::DbConfig;
use vyasa_db::connect;
use vyasa_db::migrate::migration_connection;

#[tokio::test]
async fn a_pool_behind_pgbouncer_connects_with_the_default_config() {
    let Ok(url) = std::env::var("VYASA_TEST_PGBOUNCER_URL") else {
        assert!(
            std::env::var_os("CI").is_none(),
            "CI runs a PgBouncer service; VYASA_TEST_PGBOUNCER_URL must be set"
        );
        eprintln!("VYASA_TEST_PGBOUNCER_URL is not set; CI runs this against PgBouncer");
        return;
    };
    // The defaults: a 30 s statement_timeout.
    let pool = connect(&url, &DbConfig::default())
        .await
        .expect("a pooler that refuses the startup parameter still gets a pool");
    for _ in 0..4 {
        let one: i32 = sqlx::query_scalar("SELECT 1")
            .fetch_one(&pool)
            .await
            .expect("query through the pooler");
        assert_eq!(one, 1);
    }
    // The pool fell back: the pooler refused the parameter, so the 30 s
    // limit is not on these connections (it is set on the role there).
    let limit: String = sqlx::query_scalar("SHOW statement_timeout")
        .fetch_one(&pool)
        .await
        .expect("show through the pooler");
    assert_ne!(
        limit, "30s",
        "the startup parameter did not reach the server"
    );
    // The migration connection opens through the pooler too, and adds no
    // parameter the pooler would refuse.
    let mut conn = migration_connection(&pool)
        .await
        .expect("migration connection through the pooler");
    let one: i32 = sqlx::query_scalar("SELECT 1")
        .fetch_one(&mut conn)
        .await
        .expect("query on the migration connection");
    assert_eq!(one, 1);
    pool.close().await;
}
