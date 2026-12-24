//! Serving generated documents that something polls on a timer.
//!
//! Feeds, the sitemap and robots.txt are not read by people at their own
//! pace; they are fetched on a schedule by software that never stops. A
//! reader polls a feed every few minutes for as long as anyone is
//! subscribed, and a crawler re-fetches a sitemap for as long as the site
//! exists.
//!
//! All three were served with no `Cache-Control` and no validator, so every
//! one of those polls transferred the whole document, no shared cache would
//! hold a copy, and a reader had no way to ask "has this changed?" — the
//! question the whole protocol exists to answer cheaply.

use std::cell::Cell;

use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use vyasa_themes::cache::{evaluate_if_none_match, ConditionalGet};

/// Responds with `body` plus an ETag and a lifetime, or `304` when the
/// caller already holds this exact document.
///
/// The ETag is over the rendered bytes, so it changes when and only when
/// the document does — including when a change nothing else notices, like
/// a plugin rewriting a feed item, alters the output.
pub fn cacheable(
    headers: &HeaderMap,
    content_type: &'static str,
    max_age_secs: u32,
    body: String,
) -> Response {
    // One definition of what an ETag looks like across the whole server;
    // media raw bytes are served with the same shape.
    let etag = vyasa_core::media::MediaService::etag_for(body.as_bytes());
    let cache_control = format!("public, max-age={max_age_secs}");
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());

    if matches!(
        evaluate_if_none_match(if_none_match, &etag),
        ConditionalGet::NotModified
    ) {
        // A 304 carries no body, but must repeat the validator and the
        // lifetime or the next request has nothing to revalidate against.
        return (
            StatusCode::NOT_MODIFIED,
            [(header::ETAG, etag), (header::CACHE_CONTROL, cache_control)],
        )
            .into_response();
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type.to_owned()),
            (header::ETAG, etag),
            (header::CACHE_CONTROL, cache_control),
        ],
        body,
    )
        .into_response()
}

/// How long a feed may be served without asking again.
///
/// Readers poll far more often than sites publish. Five minutes is short
/// enough that nobody notices a delay in a new post and long enough that a
/// reader checking every minute stops costing a render each time.
pub const FEED_MAX_AGE: u32 = 300;

/// How long a sitemap or robots.txt may be held.
///
/// Crawlers already decide their own re-crawl pace; this only stops a
/// burst of requests from re-rendering the same document.
pub const CRAWLER_MAX_AGE: u32 = 3600;

/// `max_age_secs`, or less when what a document shows changes before then:
/// `boundary` is when the next timed block in it opens or closes.
pub fn max_age_until(max_age_secs: u32, boundary: Option<DateTime<Utc>>) -> u32 {
    let Some(boundary) = boundary else {
        return max_age_secs;
    };
    let left = (boundary - chrono::Utc::now()).num_seconds().max(0);
    u32::try_from(left).map_or(max_age_secs, |left| left.min(max_age_secs))
}

tokio::task_local! {
    static CHANGES_AT: Cell<Option<DateTime<Utc>>>;
}

/// Runs `render`, and says when the first of the timed blocks it showed opens
/// or closes (see [`note_timed_text`]): the page holds until then.
pub async fn noting_timed_text<F: std::future::Future>(
    render: F,
) -> (F::Output, Option<DateTime<Utc>>) {
    CHANGES_AT
        .scope(Cell::new(None), async {
            let out = render.await;
            (out, CHANGES_AT.with(Cell::get))
        })
        .await
}

/// Notes that the page being rendered shows `blocks`, or text taken from
/// them. Call it before rendering them or taking the text, so that a block
/// that changes meanwhile is not missed. Outside a render it does nothing.
pub fn note_timed_text(blocks: &[vyasa_core::Block]) {
    if let Some(at) = vyasa_themes::next_timed_boundary(blocks) {
        let _ = CHANGES_AT.try_with(|first| {
            first.set(Some(first.get().map_or(at, |noted| noted.min(at))));
        });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    fn timed_until(from_now: chrono::Duration) -> Vec<vyasa_core::Block> {
        let until = (chrono::Utc::now() + from_now).to_rfc3339();
        serde_json::from_value(serde_json::json!([
            {"kind": "timed", "attrs": {"until": until}, "children": [
                {"kind": "paragraph", "attrs": {"text": "Offer."}}
            ]}
        ]))
        .expect("blocks")
    }

    #[test]
    fn a_document_is_kept_no_longer_than_its_text_holds() {
        let at = |secs| Some(chrono::Utc::now() + chrono::Duration::seconds(secs));
        assert_eq!(max_age_until(600, None), 600);
        assert_eq!(max_age_until(600, at(7200)), 600);
        assert_eq!(max_age_until(600, at(-5)), 0);
        let left = max_age_until(600, at(100));
        assert!((90..=100).contains(&left), "{left}");
    }

    #[tokio::test]
    async fn a_render_notes_when_its_text_first_changes() {
        let soon = timed_until(chrono::Duration::minutes(5));
        let later = timed_until(chrono::Duration::days(2));
        let soon_at = vyasa_themes::next_timed_boundary(&soon);
        let later_at = vyasa_themes::next_timed_boundary(&later);
        assert!(soon_at.is_some() && soon_at < later_at);
        assert_eq!(
            noting_timed_text(async { note_timed_text(&later) }).await,
            ((), later_at)
        );
        // The first change counts, whichever block was noted first.
        for pair in [[&soon, &later], [&later, &soon]] {
            let noted = noting_timed_text(async { pair.map(|b| note_timed_text(b)) }).await;
            assert_eq!(noted.1, soon_at);
        }
        // Outside a render there is nothing to note it on.
        note_timed_text(&soon);
        assert_eq!(noting_timed_text(async { 7 }).await, (7, None));
    }
}
