//! Request guards: body size limits and timeouts.
//!
//! Both wrap the whole `/api` surface; limits are generous enough for
//! media metadata but small enough to shed abuse.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// Default request body cap: 2 MiB.
pub const DEFAULT_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// The one route that legitimately carries more than that.
///
/// The media limit is the file cap plus room for the multipart envelope
/// and the alt and caption fields that ride along. It must be applied in
/// two places: here, or a declared `Content-Length` of 3 MB is refused
/// before the router ever sees it, and on the route itself, or axum's
/// multipart extractor stops reading at its own 2 MiB default. For as long
/// as only one of the two was set, every ordinary phone photo failed to
/// upload and the documented 413 never fired.
pub const MEDIA_UPLOAD_LIMIT: usize = vyasa_core::media::MAX_BYTES + 64 * 1024;

/// The body cap for this request.
fn limit_for(req: &Request<Body>) -> usize {
    if req.method() == axum::http::Method::POST && req.uri().path() == "/api/v1/media" {
        MEDIA_UPLOAD_LIMIT
    } else {
        DEFAULT_BODY_LIMIT
    }
}

/// Default per-request timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The budget of a docs bundle import: the whole archive download may take [`crate::docs_import::TIMEOUT`], then it
/// is unpacked and verified.
pub const DOCS_IMPORT_TIMEOUT: Duration =
    Duration::from_secs(crate::docs_import::TIMEOUT.as_secs() + 60);

/// The budget of a docs bundle check, activation or rollback: each may unpack a bundle on this node, and an
/// activation then probes the live channel (its search index may still be building).
pub const DOCS_BUNDLE_STEP_TIMEOUT: Duration = Duration::from_secs(300);

/// The time budget for this request.
fn timeout_for(req: &Request<Body>) -> Duration {
    if req.method() != axum::http::Method::POST {
        return DEFAULT_TIMEOUT;
    }
    let path = req.uri().path();
    if path == "/api/v1/docs/bundles" {
        DOCS_IMPORT_TIMEOUT
    } else if (path.starts_with("/api/v1/docs/bundles/")
        && (path.ends_with("/check") || path.ends_with("/activate")))
        || (path.starts_with("/api/v1/docs/channels/") && path.ends_with("/rollback"))
    {
        DOCS_BUNDLE_STEP_TIMEOUT
    } else {
        DEFAULT_TIMEOUT
    }
}

/// Enforces a request body size limit.
///
/// # Errors
///
/// Returns 413 when the declared/observed body exceeds the limit.
pub async fn body_limit(req: Request<Body>, next: Next) -> Response {
    if let Some(length) = req
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if length > limit_for(&req) {
            return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
        }
    }
    next.run(req).await
}

/// Bounds total request handling time.
///
/// Never fails; a timeout produces 504 directly.
pub async fn timeout(req: Request<Body>, next: Next) -> Response {
    let budget = timeout_for(&req);
    match tokio::time::timeout(budget, next.run(req)).await {
        Ok(response) => response,
        Err(_elapsed) => (StatusCode::GATEWAY_TIMEOUT, "request timed out").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(method: &str, path: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("request")
    }

    #[test]
    fn docs_bundle_routes_get_their_own_budgets() {
        assert_eq!(
            timeout_for(&req("POST", "/api/v1/docs/bundles")),
            DOCS_IMPORT_TIMEOUT
        );
        assert!(DOCS_IMPORT_TIMEOUT > crate::docs_import::TIMEOUT);
        for path in [
            "/api/v1/docs/bundles/abc/check",
            "/api/v1/docs/bundles/abc/activate",
            "/api/v1/docs/channels/engine/0-3/rollback",
        ] {
            assert_eq!(
                timeout_for(&req("POST", path)),
                DOCS_BUNDLE_STEP_TIMEOUT,
                "{path}"
            );
        }
        for (method, path) in [
            ("GET", "/api/v1/docs/bundles"),
            ("POST", "/api/v1/docs/bundles/abc/preview-token"),
            ("POST", "/api/v1/media"),
        ] {
            assert_eq!(
                timeout_for(&req(method, path)),
                DEFAULT_TIMEOUT,
                "{method} {path}"
            );
        }
    }
}
