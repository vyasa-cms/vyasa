//! REST surface of the SEO helpers: redirects, an entry's signals, and
//! outbound link checks.

use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use vyasa_common::AppError;

use crate::error::{ApiError, ApiResult};
use crate::middleware::Principal;
use crate::policy;
use crate::seo::{self, LinkCheck, Redirect, SeoSignals};
use crate::state::AppState;

/// Paging for the redirect list.
#[derive(Deserialize, utoipa::IntoParams, Default)]
pub struct ListRedirectsQuery {
    /// Page size, 1 to 500 (default 500).
    pub limit: Option<i64>,
    /// Rows to skip (default 0).
    pub offset: Option<i64>,
}

/// `GET /api/v1/redirects` — one page of redirects, newest first; the
/// `x-total-count` header says how many there are in all.
#[utoipa::path(get, path = "/api/v1/redirects", tag = "seo",
    security(("session_cookie" = [])),
    params(ListRedirectsQuery),
    responses((status = 200, description = "Redirects; `x-total-count` is the total", body = [Redirect])))]
pub async fn list_redirects(
    State(state): State<AppState>,
    Query(query): Query<ListRedirectsQuery>,
) -> ApiResult<(axum::http::HeaderMap, Json<Vec<Redirect>>)> {
    let (rows, total) = seo::list_redirects(
        &state.pool,
        query.limit.unwrap_or(seo::REDIRECTS_PAGE_MAX),
        query.offset.unwrap_or(0),
    )
    .await?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("x-total-count", total.into());
    Ok((headers, Json(rows)))
}

/// A redirect to write.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct RedirectBody {
    /// Old site-relative path, starting with `/`.
    pub from_path: String,
    /// New site-relative path, starting with `/`.
    pub to_path: String,
}

/// `POST /api/v1/redirects` — write one by hand.
#[utoipa::path(post, path = "/api/v1/redirects", tag = "seo",
    security(("session_cookie" = [])), request_body = RedirectBody,
    responses((status = 204, description = "Written"), (status = 400, description = "Not a site path")))]
pub async fn add_redirect(
    State(state): State<AppState>,
    Json(body): Json<RedirectBody>,
) -> ApiResult<StatusCode> {
    for p in [&body.from_path, &body.to_path] {
        if !is_site_path(p) {
            return Err(ApiError(AppError::validation(
                "paths are site-relative and start with /",
            )));
        }
    }
    seo::add_redirect(&state.pool, &body.from_path, &body.to_path).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// A path on this site: starts with `/`, and is not a network-path
/// reference a browser would take to another host. Browsers treat a
/// backslash in a URL as a slash, so `/\host` is refused like `//host`.
///
/// No control character or whitespace anywhere: browsers drop tab, CR and
/// LF from a URL before reading it, so `/<tab>/host` is `//host`.
fn is_site_path(p: &str) -> bool {
    p.starts_with('/')
        && !p.starts_with("//")
        && !p.starts_with("/\\")
        && !p.chars().any(|c| c.is_control() || c.is_whitespace())
        && p.len() <= 500
}

/// `DELETE /api/v1/redirects/{*from}` — remove one.
#[utoipa::path(delete, path = "/api/v1/redirects/{from}", tag = "seo",
    security(("session_cookie" = [])),
    params(("from" = String, Path, description = "The old path, without its leading slash")),
    responses((status = 204, description = "Removed"), (status = 404, description = "No such redirect")))]
pub async fn delete_redirect(
    State(state): State<AppState>,
    Path(from): Path<String>,
) -> ApiResult<StatusCode> {
    if !seo::delete_redirect(&state.pool, &format!("/{from}")).await? {
        return Err(ApiError(AppError::not_found("redirect", from)));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /api/v1/posts/{id}/seo-signals` — inbound links, rivals, redirects.
#[utoipa::path(get, path = "/api/v1/posts/{id}/seo-signals", tag = "seo",
    security(("session_cookie" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses((status = 200, description = "Signals", body = SeoSignals)))]
pub async fn signals(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<SeoSignals>> {
    let post = policy::post_for_edit(&state, &principal, id).await?;
    let site_url = state.options_service.site_url().await.unwrap_or_default();
    Ok(Json(
        seo::signals(&state.pool, &post, Some(site_url.as_str())).await?,
    ))
}

/// `POST /api/v1/posts/{id}/check-links` — fetch every outbound link now.
#[utoipa::path(post, path = "/api/v1/posts/{id}/check-links", tag = "seo",
    security(("session_cookie" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses((status = 200, description = "What is broken", body = LinkCheck)))]
pub async fn check_links(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<LinkCheck>> {
    let post = policy::post_for_edit(&state, &principal, id).await?;
    Ok(Json(seo::check_links(&state.pool, &post).await?))
}

/// `GET /api/v1/posts/{id}/link-check` — the last check, if any.
#[utoipa::path(get, path = "/api/v1/posts/{id}/link-check", tag = "seo",
    security(("session_cookie" = [])),
    params(("id" = i64, Path, description = "Post id")),
    responses((status = 200, description = "Last check", body = LinkCheck), (status = 404, description = "Never checked")))]
pub async fn last_check(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<i64>,
) -> ApiResult<Json<LinkCheck>> {
    policy::post_for_edit(&state, &principal, id).await?;
    match seo::last_check(&state.pool, id).await? {
        Some(c) => Ok(Json(c)),
        None => Err(ApiError(AppError::not_found("link_check", id))),
    }
}

#[cfg(test)]
mod redirect_path_tests {
    use super::is_site_path;

    #[test]
    fn only_paths_on_this_site_are_redirect_targets() {
        assert!(is_site_path("/new-home"));
        assert!(is_site_path("/a/b?c=d"));
        for other_host in ["//evil.example", "https://evil.example", "evil", ""] {
            assert!(!is_site_path(other_host), "{other_host:?}");
        }
        // Browsers read a backslash after the first slash as a second
        // slash, so `/\host` is `//host`.
        for other_host in ["/\\evil.example", "/\\/evil.example", "\\\\evil.example"] {
            assert!(!is_site_path(other_host), "{other_host:?}");
        }
        // Browsers drop tab, CR and LF from a URL before reading it, so a
        // control character or whitespace anywhere could hide `//`.
        for hidden in [
            "/\t/evil.example",
            "/\t\\evil",
            "/\n/evil",
            "/\r//evil",
            "/ /evil",
            "/ok\u{0}",
            "/a b",
            "/\u{7f}/evil",
        ] {
            assert!(!is_site_path(hidden), "{hidden:?}");
        }
        assert!(!is_site_path(&format!("/{}", "a".repeat(500))));
    }
}

/// The text of a card to draw.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct SocialCardDraft {
    /// The large text.
    pub title: String,
    /// The label line; the theme places it. Empty for none.
    #[serde(default)]
    pub subtitle: String,
}

/// `POST /api/v1/social-cards/draft` — a PNG of the active theme's card
/// with the given text, to look at or save. Nothing is stored against an
/// entry or published. Text the card would cut is refused. It does not
/// need the `social_cards` option, which only governs pages' own cards.
#[utoipa::path(post, path = "/api/v1/social-cards/draft", tag = "seo",
    security(("session_cookie" = [])),
    request_body = SocialCardDraft,
    responses(
        (status = 200, description = "The card", content_type = "image/png", body = crate::rest::upload_schema::RawBytes),
        (status = 400, description = "The text does not fit, or the theme has no usable card layout", body = crate::error::ApiErrorBody),
        (status = 401, description = "Not signed in", body = crate::error::ApiErrorBody),
        (status = 403, description = "Needs edit_posts, or the request is from another origin (that answer is plain text)", body = crate::error::ApiErrorBody),
        (status = 413, description = "The body is over 8 KiB", content_type = "text/plain", body = String),
        (status = 429, description = "Another draft card is being drawn: try again", body = crate::error::ApiErrorBody),
        (status = 500, description = "The card could not be drawn", body = crate::error::ApiErrorBody)))]
pub async fn draft_social_card(
    State(state): State<AppState>,
    Json(draft): Json<SocialCardDraft>,
) -> ApiResult<impl IntoResponse> {
    let source = match crate::public::routes::active_card(&state).await? {
        Some(Ok(source)) => source,
        Some(Err(e)) => return Err(ApiError(AppError::validation(e))),
        None => {
            return Err(ApiError(AppError::validation(
                "the active theme has no social card layout",
            )))
        }
    };
    let (title, label) = source
        .theme
        .fit(&draft.title, &draft.subtitle)
        .map_err(|e| ApiError(AppError::validation(e.to_string())))?;
    let png = state
        .social_cards
        .draft_png(source, title, label)
        .await
        .map_err(|e| {
            ApiError(match e {
                crate::social_card::DraftError::Busy => AppError::RateLimited {
                    message: "another card is being drawn: try again in a moment".to_owned(),
                },
                crate::social_card::DraftError::Failed => {
                    AppError::internal_msg("the card could not be drawn")
                }
            })
        })?;
    Ok(([(header::CONTENT_TYPE, "image/png")], png))
}

/// Whether the active theme can draw social cards, for the settings page.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct SocialCardStatus {
    /// The active theme declares a card layout and it loads: the
    /// `social_cards` option takes effect.
    pub available: bool,
    /// Why the declared layout cannot be used; `None` when it can, or when
    /// the theme declares none.
    pub error: Option<String>,
    /// The post types the layout covers.
    pub post_types: Vec<String>,
    /// Covered post types the server does not know (no built-in, plugin
    /// or administrator type has the name). A notice only: cards stay on,
    /// but entries of these types cannot exist until one is added.
    pub unknown_post_types: Vec<String>,
}

/// `GET /api/v1/social-cards` — the active theme's card layout status.
#[utoipa::path(get, path = "/api/v1/social-cards", tag = "seo",
    security(("session_cookie" = [])),
    responses((status = 200, description = "Card layout status", body = SocialCardStatus)))]
pub async fn social_card_status(
    State(state): State<AppState>,
) -> ApiResult<Json<SocialCardStatus>> {
    let card = crate::public::routes::active_card(&state).await?;
    Ok(Json(match card {
        Some(Ok(source)) => {
            let post_types = source.theme.layout().post_types.clone();
            SocialCardStatus {
                available: true,
                error: None,
                unknown_post_types: crate::social_card::unknown_post_types(&state, &post_types)
                    .await,
                post_types,
            }
        }
        Some(Err(e)) => SocialCardStatus {
            available: false,
            error: Some(e),
            post_types: Vec::new(),
            unknown_post_types: Vec::new(),
        },
        None => SocialCardStatus {
            available: false,
            error: None,
            post_types: Vec::new(),
            unknown_post_types: Vec::new(),
        },
    }))
}
