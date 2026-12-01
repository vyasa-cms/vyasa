//! Connection pool construction.
//!
//! Pools are built from [`VyasaConfig`] (or a raw URL for tests and
//! tooling) with the sizes and timeouts configured in
//! [`vyasa_common::DbConfig`].

use std::str::FromStr;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use vyasa_common::{AppError, DbConfig, VyasaConfig};

/// Builds [`PgConnectOptions`] from a `postgres://` URL.
///
/// # Errors
///
/// Returns [`AppError::Validation`] when the URL cannot be parsed.
pub fn connect_options(url: &str) -> Result<PgConnectOptions, AppError> {
    PgConnectOptions::from_str(url)
        .map_err(|err| AppError::validation(format!("invalid database_url: {err}")))
}

/// Connects a pool to `url` using the sizes/timeouts from `db`.
///
/// A non-zero [`DbConfig::statement_timeout_secs`] is sent as the
/// `statement_timeout` startup parameter (appended to any `options=` in the
/// URL, so it wins over a `-c statement_timeout` there). A connection
/// pooler that refuses the parameter (PgBouncer, and so Neon's pooled
/// endpoint: `unsupported startup parameter`) gets a warning and a pool
/// without it; set the limit on the database role there instead
/// (`ALTER ROLE <role> SET statement_timeout = '30s'`).
///
/// # Errors
///
/// Returns [`AppError::Db`] when the connection cannot be established
/// within the configured timeout.
pub async fn connect(url: &str, db: &DbConfig) -> Result<PgPool, AppError> {
    let plain = connect_options(url)?;
    if db.statement_timeout_secs == 0 {
        return connect_pool(plain, db).await;
    }
    // A startup parameter, so every physical connection has it from the
    // first statement on.
    let limited = plain.clone().options([(
        "statement_timeout",
        format!("{}s", db.statement_timeout_secs),
    )]);
    match connect_pool(limited, db).await {
        Err(err) if refuses_startup_parameter(&err) => {
            tracing::warn!(
                "the database (a connection pooler?) refuses the statement_timeout \
                 startup parameter; connecting without it. Set it on the role instead: \
                 ALTER ROLE <role> SET statement_timeout = '30s'"
            );
            connect_pool(plain, db).await
        }
        other => other,
    }
}

/// PgBouncer's refusal of a startup parameter it does not track
/// (`unsupported startup parameter: options` or `... in options: ...`).
fn refuses_startup_parameter(err: &AppError) -> bool {
    err.to_string().contains("unsupported startup parameter")
}

async fn connect_pool(options: PgConnectOptions, db: &DbConfig) -> Result<PgPool, AppError> {
    // `acquire_timeout` bounds the whole acquire path, including
    // establishing new physical connections.
    PgPoolOptions::new()
        .max_connections(db.max_connections)
        .acquire_timeout(Duration::from_secs(db.acquire_timeout_secs))
        .connect_with(options)
        .await
        .map_err(|err| {
            // The sqlx error can embed the DSN; log only its kind + message.
            AppError::db(format!("failed to connect to database: {err}"))
        })
}

/// Connects a pool from the application configuration.
///
/// # Errors
///
/// Returns [`AppError::Db`] when the connection cannot be established.
pub async fn pool(config: &VyasaConfig) -> Result<PgPool, AppError> {
    connect(config.database_url.expose(), &config.db).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pgbouncer_refusals_are_recognised() {
        for msg in [
            "failed to connect to database: error returned from database: unsupported startup parameter: options",
            "failed to connect to database: error returned from database: unsupported startup parameter in options: statement_timeout",
        ] {
            assert!(refuses_startup_parameter(&AppError::db(msg)), "{msg}");
        }
        assert!(!refuses_startup_parameter(&AppError::db(
            "failed to connect to database: password authentication failed"
        )));
    }
}
