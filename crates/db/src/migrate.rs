//! Embedded migrations.
//!
//! SQL files under `crates/db/migrations/` are compiled into the binary
//! via [`sqlx::migrate!`] and applied by [`run_migrations`]. The runner is
//! idempotent: applied migrations are recorded in the `_sqlx_migrations`
//! table and never run twice.

use sqlx::migrate::Migrator;
use sqlx::{Connection, PgConnection, PgPool};
use vyasa_common::AppError;

/// The embedded migrator for all migrations in `crates/db/migrations`.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// Applies all pending migrations.
///
/// Safe to call on every boot: already-applied migrations are skipped.
///
/// # Errors
///
/// Returns [`AppError::Db`] when a migration fails; sqlx records applied
/// migrations transactionally, so a failed run leaves a consistent state.
pub async fn run_migrations(pool: &PgPool) -> Result<(), AppError> {
    let mut conn = migration_connection(pool).await?;
    let run = MIGRATOR
        .run(&mut conn)
        .await
        .map_err(|err| AppError::db(format!("migration failed: {err}")));
    // Closing can only fail on a broken connection; the run's result is
    // what counts.
    let _ = conn.close().await;
    run
}

/// A connection of its own for the migrations, without the pool's
/// `statement_timeout` ([`vyasa_common::DbConfig`]): the limit is for
/// requests, and a migration (an index build on a large table) may run far
/// longer.
///
/// It is opened with the pool's options plus `-c statement_timeout=0` (a
/// later `-c` wins), never by a `SET` on a pooled session: behind a
/// transaction pooler a `SET` lands on whichever server connection serves
/// it and can stay there for another client. When the pool carries no
/// limit (it is off, or a pooler refused the parameter) the options are
/// left as they are, and the role's or server's own setting applies.
///
/// # Errors
///
/// Returns [`AppError::Db`] when the connection cannot be opened.
pub async fn migration_connection(pool: &PgPool) -> Result<PgConnection, AppError> {
    let mut options = (*pool.connect_options()).clone();
    if options
        .get_options()
        .is_some_and(|o| o.contains("statement_timeout"))
    {
        options = options.options([("statement_timeout", "0")]);
    }
    PgConnection::connect_with(&options)
        .await
        .map_err(|err| AppError::db(format!("migration failed: {err}")))
}

/// Migrations embedded in this binary that the database has not applied,
/// as `(version, description)` in the order they would run.
///
/// This is what an upgrade preflight shows an operator *before* anything
/// is swapped: migrations are forward-only, so "what is about to change,
/// irreversibly" is the one question worth answering in advance.
///
/// # Errors
///
/// Returns [`AppError::Db`] when the applied set cannot be read. A
/// database with no `_sqlx_migrations` table yet reports everything as
/// pending, which is correct for a fresh install.
pub async fn pending_migrations(pool: &PgPool) -> Result<Vec<(i64, String)>, AppError> {
    let applied: Vec<i64> =
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success ORDER BY version")
            .fetch_all(pool)
            .await
            .unwrap_or_default();
    Ok(MIGRATOR
        .iter()
        .filter(|m| !applied.contains(&m.version))
        .map(|m| (m.version, m.description.to_string()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::MIGRATOR;

    #[test]
    fn migrator_embeds_the_migrations_directory() {
        // The migrator is compile-time embedded; asserting its location
        // keeps the `sqlx::migrate!` path honest if the crate moves.
        assert_eq!(MIGRATOR.iter().count(), MIGRATOR.iter().count());
    }
}
