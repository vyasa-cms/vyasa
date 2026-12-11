//! `/docs/_preview/{bundle_id}/…`: a bundle before it serves a channel (docs bundles stage 2b, step 3; design
//! section 5, step 3), behind `VYASA_DOCS_BUNDLES`.
//!
//! Open to a session or API key holding `publish_docs`, or to a preview token for that one bundle
//! ([`vyasa_core::docs_bundles::preview`], minted by `POST /api/v1/docs/bundles/{bundle_id}/preview-token`). A token
//! given as `?token=` is also set as a cookie scoped to the bundle's preview path, so links followed from the first
//! page stay open. Every answer is `private, no-store` and `noindex`.
//!
//! The page is the bundle's page in the site's docs layout, with a one-channel map built from the bundle's own
//! manifest (no version switcher, no banner, no canonical), and its links to `/docs/<product>/<slug>/…` moved below
//! the preview. Only bundles whose HTML passed verify are shown ([`preview::PREVIEWABLE`]). `_search` is not served
//! here: the check queries the bundle's index directly.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use vyasa_core::docs_bundles::{is_bundle_id, preview, ChannelMap, Lookup};
use vyasa_core::user::Capability;
use vyasa_db::repo::docs_bundles::DocsChannelRow;

use super::docs_bundles::{
    asset_response, page_response, private_response, unpack_in_background, DocsBundles, RequestMap,
    Served, PRIVATE,
};
use super::routes;
use crate::middleware::MaybePrincipal;
use crate::state::AppState;

/// The cookie a `?token=` sets, scoped to one bundle's preview path.
pub const COOKIE: &str = "vy_docs_preview";

/// `?token=` on a preview address.
#[derive(Debug, Default, Deserialize)]
pub struct PreviewParams {
    /// A preview token for the bundle.
    pub token: Option<String>,
}

/// `GET /docs/_preview/{bundle_id}`.
pub async fn root(
    State(state): State<AppState>,
    Path(bundle_id): Path<String>,
    params: Result<Query<PreviewParams>, axum::extract::rejection::QueryRejection>,
    principal: MaybePrincipal,
    headers: HeaderMap,
) -> Response {
    let params = params.map(|Query(p)| p).unwrap_or_default();
    serve(&state, &bundle_id, "", false, params, principal, &headers).await
}

/// `GET /docs/_preview/{bundle_id}/`.
pub async fn root_slash(
    State(state): State<AppState>,
    Path(bundle_id): Path<String>,
    params: Result<Query<PreviewParams>, axum::extract::rejection::QueryRejection>,
    principal: MaybePrincipal,
    headers: HeaderMap,
) -> Response {
    let params = params.map(|Query(p)| p).unwrap_or_default();
    serve(&state, &bundle_id, "", true, params, principal, &headers).await
}

/// `GET /docs/_preview/{bundle_id}/{*path}`.
pub async fn page(
    State(state): State<AppState>,
    Path((bundle_id, path)): Path<(String, String)>,
    params: Result<Query<PreviewParams>, axum::extract::rejection::QueryRejection>,
    principal: MaybePrincipal,
    headers: HeaderMap,
) -> Response {
    let params = params.map(|Query(p)| p).unwrap_or_default();
    serve(
        &state, &bundle_id, &path, false, params, principal, &headers,
    )
    .await
}

/// Who may see the preview.
#[derive(Debug, PartialEq, Eq)]
pub enum Access {
    /// A valid `?token=`: answer, and set the cookie (the token, good until the expiry).
    Token(String, i64),
    /// A valid cookie, or a principal holding `publish_docs`.
    Open,
    /// A token was given and is not valid.
    BadToken,
    /// No credential.
    Closed,
}

/// The access decision for `bundle_id` at `now`, without I/O: a `?token=` first, then the principal, then the
/// cookie. A bad `?token=` is refused even when another credential would open the page, so a checker never passes
/// on a token that does not work.
#[must_use]
pub fn access(
    secret: &[u8],
    bundle_id: &str,
    now: i64,
    query_token: Option<&str>,
    principal_may_publish: bool,
    cookie_token: Option<&str>,
) -> Access {
    if let Some(t) = query_token {
        return match preview::verify(t, secret, bundle_id, now) {
            Ok(exp) => Access::Token(t.to_owned(), exp),
            Err(_) => Access::BadToken,
        };
    }
    if principal_may_publish
        || cookie_token.is_some_and(|t| preview::verify(t, secret, bundle_id, now).is_ok())
    {
        return Access::Open;
    }
    Access::Closed
}

/// The value of the cookie `name` in a `Cookie` header.
fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            (k == name).then_some(v)
        })
}

async fn serve(
    state: &AppState,
    bundle_id: &str,
    path: &str,
    trailing: bool,
    params: PreviewParams,
    MaybePrincipal(principal): MaybePrincipal,
    headers: &HeaderMap,
) -> Response {
    let Some(docs) = state.docs_bundles.clone() else {
        return private(routes::missing(state).await);
    };
    if !is_bundle_id(bundle_id) {
        return private(routes::missing(state).await);
    }
    let may_publish = principal.is_some_and(|p| p.ensure(Capability::PublishDocs).is_ok());
    let now = chrono::Utc::now().timestamp();
    let set_cookie = match access(
        &state.private_token_secret,
        bundle_id,
        now,
        params.token.as_deref(),
        may_publish,
        cookie(headers, COOKIE),
    ) {
        Access::Token(token, exp) => Some((token, exp)),
        Access::Open => None,
        Access::BadToken => {
            return private_response(
                StatusCode::FORBIDDEN,
                "invalid or expired docs preview token",
            )
        }
        Access::Closed => {
            return private_response(
                StatusCode::FORBIDDEN,
                "a docs preview needs a preview token or a session with publish_docs",
            )
        }
    };
    // Every answer past the access check, assets and a missing theme's 503 included, is private and noindex.
    let mut response = private(answer(state, &docs, bundle_id, path, trailing, headers).await);
    if let Some((token, exp)) = set_cookie {
        let secure = if crate::feeds::origin_from_headers(headers).starts_with("https://") {
            "; Secure"
        } else {
            ""
        };
        let value = format!(
            "{COOKIE}={token}; Path={}; HttpOnly; SameSite=Lax{secure}; Max-Age={}",
            preview::address(bundle_id, ""),
            (exp - now).max(0)
        );
        if let Ok(v) = HeaderValue::from_str(&value) {
            response.headers_mut().append(header::SET_COOKIE, v);
        }
    }
    response
}

/// The preview's answer once access is granted.
async fn answer(
    state: &AppState,
    docs: &Arc<DocsBundles>,
    bundle_id: &str,
    path: &str,
    trailing: bool,
    headers: &HeaderMap,
) -> Response {
    match docs.repo.bundle(bundle_id).await {
        Ok(Some(b)) if preview::PREVIEWABLE.contains(&b.state.as_str()) => {}
        Ok(_) => return private(routes::missing(state).await),
        Err(e) => {
            tracing::error!(error = %e, "docs bundle could not be read");
            return private(crate::public::errors::internal_error());
        }
    }
    if !docs.cache.is_unpacked(bundle_id) {
        unpack_in_background(state, docs, bundle_id.to_owned());
        let mut r = private_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "This docs bundle is being unpacked on this node; try again in a few seconds.",
        );
        r.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("10"));
        return r;
    }
    if trailing {
        return moved(&preview::address(bundle_id, ""));
    }
    if let Some(trimmed) = path.strip_suffix('/') {
        return moved(&preview::address(bundle_id, trimmed.trim_end_matches('/')));
    }
    if let Some(name) = path.strip_prefix("_assets/") {
        return match docs.cache.asset(bundle_id, name) {
            Ok(Some(file)) => asset_response(file, PRIVATE).await,
            Ok(None) => private(routes::missing(state).await),
            Err(e) => {
                tracing::error!(error = %e, "docs bundle asset read failed");
                private(crate::public::errors::internal_error())
            }
        };
    }
    let looked_up = {
        let (cache, id, p) = (
            Arc::clone(&docs.cache),
            bundle_id.to_owned(),
            path.to_owned(),
        );
        tokio::task::spawn_blocking(move || {
            let index = cache.index(&id)?;
            let lookup = if p == "_search" {
                Lookup::Missing
            } else {
                cache.lookup(&id, &p)?
            };
            Ok::<_, vyasa_common::AppError>((index, lookup))
        })
        .await
    };
    let (index, lookup) = match looked_up {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => {
            tracing::error!(error = %e, "docs bundle read failed");
            return private(crate::public::errors::internal_error());
        }
        Err(e) => {
            tracing::error!(error = %e, "docs bundle task failed");
            return private(crate::public::errors::internal_error());
        }
    };
    match lookup {
        Lookup::Page(page) => {
            let m = &index.manifest;
            // Built here, not read: never the held map.
            let map = RequestMap {
                map: Arc::new(one_channel(
                    &m.product,
                    &m.version_slug,
                    &m.label,
                    bundle_id,
                )),
                held: false,
            };
            let at = Served {
                product: m.product.clone(),
                slug: m.version_slug.clone(),
                bundle_id: bundle_id.to_owned(),
                path: path.to_owned(),
                preview: true,
            };
            Box::pin(page_response(state, docs, &map, at, *page, headers)).await
        }
        Lookup::Redirect(to) => moved(&preview::address(bundle_id, &to)),
        Lookup::Missing => private(routes::missing(state).await),
    }
}

/// The map a preview renders with: the bundle as the only, latest channel of its product.
#[must_use]
pub fn one_channel(product: &str, slug: &str, label: &str, bundle_id: &str) -> ChannelMap {
    ChannelMap::from_rows(
        0,
        vec![DocsChannelRow {
            product: product.to_owned(),
            slug: slug.to_owned(),
            label: label.to_owned(),
            position: 0,
            latest: true,
            active_bundle: Some(bundle_id.to_owned()),
            previous_bundle: None,
            frozen: false,
        }],
    )
}

fn moved(to: &str) -> Response {
    // 302, not 301: a preview address lives only until its bundle goes live, so no client should remember the move.
    match HeaderValue::from_str(to) {
        Ok(value) => private_response(StatusCode::FOUND, [(header::LOCATION, value)]),
        Err(_) => private(crate::public::errors::internal_error()),
    }
}

/// `response` made `private, no-store` and `noindex`.
fn private(response: Response) -> Response {
    let status = response.status();
    private_response(status, response)
}

#[cfg(test)]
#[path = "docs_preview_tests.rs"]
mod tests;
