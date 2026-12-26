//! `/go/<name>`: the outbound-click redirect table.
//!
//! A link on the site (GitHub, PyPI, the install command's docs page) points at `/go/<name>`; the server counts the
//! click, then redirects. Counting happens here, on the server, so no script has to run in the visitor's browser.
//! A link marked `conversion` also counts as a conversion. Requests that opted out (`DNT`, `Sec-GPC`, the internal
//! header, a signed-in session) and crawlers are redirected and not counted.

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap};
use axum::response::{IntoResponse, Redirect, Response};
use vyasa_db::repo::audience::dim;

use crate::state::AppState;

/// True for a name a link can have: 1 to 64 of `a-z`, `0-9`, `-`, `_`.
#[must_use]
pub fn valid_link_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// A redirect target the table may hold, as stored and sent: an absolute `http` or `https` URL with a host, in the
/// parser's serialisation (ASCII, percent-encoded, no spaces or control characters), so it always fits a `Location`
/// header. `None` for anything else.
#[must_use]
pub fn safe_target(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
        .map(String::from)
}

/// `GET /go/{name}` — count the click and redirect; an unknown name is the site's 404.
pub async fn go(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    // A row written before targets were stored serialised is serialised here.
    let (link, target) = match state.audience.link(&name).await {
        Ok(Some(link)) => match safe_target(&link.url) {
            Some(target) => (link, target),
            None => return crate::public::errors::not_found_themed(&state).await,
        },
        _ => return crate::public::errors::not_found_themed(&state).await,
    };
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    if !crate::analytics::opted_out(&headers) && !crate::analytics::is_bot(ua) {
        let audience = state.audience.clone();
        let (name, conversion) = (link.name.clone(), link.conversion);
        crate::analytics::spawn_bounded(async move {
            let counted = audience.count(dim::OUTBOUND, &name, "", 1).await;
            let converted = if conversion {
                audience.count(dim::CONVERSION, &name, "", 1).await
            } else {
                Ok(())
            };
            if let Err(err) = counted.and(converted) {
                tracing::debug!("click not recorded: {err}");
            }
        });
    }
    let mut response = Redirect::temporary(&target).into_response();
    response.headers_mut().insert(
        "x-robots-tag",
        axum::http::HeaderValue::from_static("noindex"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::{safe_target, valid_link_name};

    #[test]
    fn names_are_short_and_plain() {
        assert!(valid_link_name("github"));
        assert!(valid_link_name("install-docs_2"));
        assert!(!valid_link_name(""));
        assert!(!valid_link_name("Has Space"));
        assert!(!valid_link_name("a/b"));
        assert!(!valid_link_name(&"a".repeat(65)));
    }

    #[test]
    fn only_web_urls_are_targets() {
        assert_eq!(
            safe_target("https://github.com/vyasa-cms/vyasa").as_deref(),
            Some("https://github.com/vyasa-cms/vyasa")
        );
        assert_eq!(
            safe_target("http://example.com/x?y=1").as_deref(),
            Some("http://example.com/x?y=1")
        );
        assert_eq!(safe_target("javascript:alert(1)"), None);
        assert_eq!(safe_target("/relative"), None);
        assert_eq!(safe_target("ftp://example.com"), None);
        assert_eq!(safe_target("https://"), None);
    }

    #[test]
    fn a_target_is_kept_in_a_form_a_location_header_can_carry() {
        for (typed, kept) in [
            ("https://example.com/café", "https://example.com/caf%C3%A9"),
            ("  https://example.com/a", "https://example.com/a"),
            ("https://exa\tmple.com/a\nb", "https://example.com/ab"),
            ("https://bücher.example/", "https://xn--bcher-kva.example/"),
        ] {
            let target = safe_target(typed).expect(typed);
            assert_eq!(target, kept);
            let response = axum::response::IntoResponse::into_response(
                axum::response::Redirect::temporary(&target),
            );
            assert_eq!(
                response.status(),
                axum::http::StatusCode::TEMPORARY_REDIRECT,
                "{typed}"
            );
            assert_eq!(response.headers()[axum::http::header::LOCATION], kept);
        }
    }
}
