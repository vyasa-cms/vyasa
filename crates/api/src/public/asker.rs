//! Showing the "Ask this site" box only to people who may use it.
//!
//! Pages are cached once and served to everyone, so a box that only some
//! people may see must never reach that cache. While a page is rendered for
//! somebody who may ask, this module says so to the block, and notes whether
//! the page then showed the box. Such a page is not stored, here or by
//! anything between the site and the browser.

use std::cell::Cell;

use axum::extract::{FromRequestParts, Request, State};
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::Response;

use crate::middleware::{CurrentUser, Principal};
use crate::state::AppState;

tokio::task_local! {
    /// Set while a page is made for somebody who may ask; true once the page
    /// has shown the box.
    static BOX_SHOWN: Cell<bool>;
}

/// Whether the page is being made for somebody who may ask.
pub fn is_here() -> bool {
    BOX_SHOWN.try_with(|_| ()).is_ok()
}

/// Whether the box may be shown on this page. A yes marks the page as one
/// that shows it.
pub fn show_box() -> bool {
    BOX_SHOWN.try_with(|shown| shown.set(true)).is_ok()
}

/// Whether this page shows the box, and so must not be stored.
pub fn box_shown() -> bool {
    BOX_SHOWN.try_with(Cell::get).unwrap_or(false)
}

/// Finds out whether a page is read by somebody who may ask, and keeps a page
/// that shows the box out of every shared cache.
///
/// Visitors cost nothing: without a session cookie, or with the feature off,
/// the request goes straight on.
pub async fn know_the_asker(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let is_page = matches!(*request.method(), Method::GET | Method::HEAD);
    let (mut parts, body) = request.into_parts();
    let may_ask = is_page
        && CurrentUser::token_from_headers(&parts).is_some()
        && crate::rest::ask::is_open(&state).await
        && match CurrentUser::from_request_parts(&mut parts, &state).await {
            Ok(user) => crate::rest::ask::may_ask(&state, Some(&Principal::Session(user))).await,
            Err(_) => false,
        };
    let request = Request::from_parts(parts, body);
    if !may_ask {
        return next.run(request).await;
    }
    let (mut response, shown) = BOX_SHOWN
        .scope(Cell::new(false), async {
            let response = next.run(request).await;
            (response, box_shown())
        })
        .await;
    if shown {
        let headers = response.headers_mut();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        headers.append(header::VARY, HeaderValue::from_static("Cookie"));
        headers.remove(header::ETAG);
    }
    response
}
