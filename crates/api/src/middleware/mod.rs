//! HTTP middleware: auth extractors and request guards.

pub mod api_key;
pub mod auth;
pub mod guards;
pub mod principal;

pub use auth::{request_context, CurrentUser, SESSION_COOKIE};
pub use principal::{MaybePrincipal, Principal};

pub mod csrf;
pub mod demo;
pub mod headers;
pub mod lockout;
pub mod rate_limit;

/// Runs one request with cached option reads (`vyasa_db::repo::options`):
/// its first option read checks the options' version in the database, the
/// rest are served from the cache while no write has happened.
pub async fn option_reads(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    vyasa_db::repo::options::request_scope(next.run(req)).await
}
