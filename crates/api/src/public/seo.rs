//! sitemap.xml + robots.txt for the public site.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::state::AppState;

/// Whether a published entry is listed in the llms files: not
/// password-protected, not marked `noindex` (`seo_noindex` in its meta, the
/// rule the site's own search applies), and not pointing at another address
/// as its canonical (an older docs version, whose text the latest already
/// carries), the rule the sitemap applies. `own_path` is the entry's path.
fn advertised(p: &vyasa_db::content_models::PostRow, base: &str, own_path: &str) -> bool {
    p.password_hash.is_none()
        && !crate::search_indexer::asks_noindex(&p.meta)
        && !crate::public::page_meta::canonical_is_elsewhere(&p.meta, base, own_path)
}

/// The site's absolute base URL.
///
/// Both documents here are consumed by machines that follow the URLs they
/// contain, so a wrong host is not a cosmetic problem: the sitemap and
/// robots.txt previously hardcoded `http://localhost:8080`, which told every
/// crawler that the whole site lived on their own loopback address.
async fn base_url(state: &AppState, headers: &HeaderMap) -> String {
    match state.options_service.site_url().await {
        Ok(url) if !url.is_empty() => url,
        _ => crate::feeds::origin_from_headers(headers),
    }
}

use vyasa_db::content_models::{PostStatus, PostType};
use vyasa_db::repo::PostFilter;

/// An entry that asks search engines to skip it (`seo_noindex`), or whose
/// head names another address as its canonical (an older docs version), is
/// not listed: the sitemap names the pages worth indexing, and a crawler sent
/// to a page that points elsewhere wastes the visit. A canonical equal to the
/// entry's own address, or one the head ignores, leaves it listed.
fn kept_out_of_sitemap(meta: &serde_json::Value, base: &str, own_path: &str) -> bool {
    // One noindex rule for the sitemap, search and the llms files.
    crate::search_indexer::asks_noindex(meta)
        || crate::public::page_meta::canonical_is_elsewhere(meta, base, own_path)
}

/// `GET /sitemap.xml` — published posts and pages.
pub async fn sitemap(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let pattern = crate::permalinks::pattern(&state).await;
    let base = base_url(&state, &headers).await;
    let filter = PostFilter {
        status: Some(PostStatus::Published),
        limit: 1000,
        ..PostFilter::default()
    };
    let Ok(rows) = state.posts.list(&filter).await else {
        return internal();
    };
    // Reusable block patterns have no public route, so listing them only
    // sends crawlers to 404s; nor do entries of a type no longer served
    // publicly.
    let public_custom = crate::policy::PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let rows: Vec<_> = rows
        .into_iter()
        .filter(|p| public_custom.opens(p.post_type))
        .collect();
    let mut xml = String::from(r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    xml.push_str("<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">");

    // The home page. It was missing entirely: the sitemap listed every post
    // and page and left out the one URL the site is actually at, which is
    // the first thing a crawler looks for. Its `lastmod` is the newest
    // thing on it, since that is when the front page last changed.
    xml.push_str("<url><loc>");
    xml.push_str(&esc(&format!("{base}/")));
    xml.push_str("</loc>");
    if let Some(newest) = rows.iter().map(|p| p.updated_at).max() {
        xml.push_str("<lastmod>");
        xml.push_str(&newest.format("%Y-%m-%d").to_string());
        xml.push_str("</lastmod>");
    }
    xml.push_str("</url>");

    // Custom-type archives: /{base} lists a type's entries, and a
    // crawler that only ever sees entry URLs never learns the shelf they
    // sit on. Only public types with archives — the same rule the router
    // applies.
    for decl in crate::entry_fields::served_types(&state.plugin_surface, &state.pool).await {
        // A hierarchical type has no listing: its address redirects to the
        // first root, which the entries below already list.
        if !decl.public || !decl.has_archive || decl.hierarchical {
            continue;
        }
        // Only archives that hold something: an empty listing wastes a
        // crawl, and a URL without a lastmod would break the sitemap's own
        // rule that every entry says when it changed.
        let Some(newest) = rows
            .iter()
            .filter(|p| p.post_type.as_str() == decl.slug)
            .map(|p| p.updated_at)
            .max()
        else {
            continue;
        };
        // The router serves a page of the same name instead of the archive.
        if state
            .posts
            .get_by_slug(PostType::Page, &decl.base)
            .await
            .is_ok()
        {
            continue;
        }
        xml.push_str("<url><loc>");
        xml.push_str(&esc(&format!("{base}{}", decl.archive_path())));
        xml.push_str("</loc><lastmod>");
        xml.push_str(&newest.format("%Y-%m-%d").to_string());
        xml.push_str("</lastmod></url>");
    }

    for p in &rows {
        // A protected entry is `noindex` when fetched, so listing it only
        // sends a crawler to a page that then refuses to be indexed.
        let path = pattern.path_for(p);
        if p.password_hash.is_some() || kept_out_of_sitemap(&p.meta, &base, &path) {
            continue;
        }
        // The one permalink rule, not a second copy of it. The copy here
        // knew Page and "everything else", so a plugin's `book` entry —
        // published at /book/{slug} — was advertised at /post/{slug}, and
        // every custom-type URL a crawler was handed was a 404. The feeds
        // had the same bug and the same fix.
        xml.push_str("<url><loc>");
        xml.push_str(&esc(&format!("{base}{path}")));
        // Without a `lastmod` a crawler has no way to tell an edited page
        // from an untouched one, so it either re-fetches everything or
        // re-fetches nothing. Date precision is deliberate: to the second
        // it changes on every republish and stops meaning anything.
        xml.push_str("</loc><lastmod>");
        xml.push_str(&p.updated_at.format("%Y-%m-%d").to_string());
        xml.push_str("</lastmod></url>");
    }
    xml.push_str("</urlset>");
    crate::public::cacheable::cacheable(
        &headers,
        "application/xml; charset=utf-8",
        crate::public::cacheable::CRAWLER_MAX_AGE,
        xml,
    )
}

/// `GET /robots.txt` — allow all, point at the sitemap.
pub async fn robots(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let closed = state.config.demo.enabled || state.options_service.discourage_indexing().await;
    let base = base_url(&state, &headers).await;
    crate::public::cacheable::cacheable(
        &headers,
        "text/plain; charset=utf-8",
        crate::public::cacheable::CRAWLER_MAX_AGE,
        // The admin is disallowed not as a security measure — it requires
        // authentication regardless — but so crawlers do not spend their
        // budget on a login screen.
        // A demo is a sandbox that resets every hour: nothing in it should
        // end up in a search index.
        if closed {
            "User-agent: *\nDisallow: /\n".to_owned()
        } else {
            format!("User-agent: *\nAllow: /\nDisallow: /admin\nSitemap: {base}/sitemap.xml\n")
        },
    )
}

/// What `llms.txt` says after an entry's link: the author's own text for
/// it (`meta.llms_text`), or the excerpt. The author's text is one line of
/// plain words, so a line break, link or tag in it cannot look like another
/// entry of the index.
fn llms_line_text(post: &vyasa_db::content_models::PostRow) -> String {
    let own = post
        .meta
        .get(vyasa_core::aeo::ENTRY_TEXT)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if own.is_empty() {
        return post.excerpt.as_deref().unwrap_or("").trim().to_owned();
    }
    let mut out = String::with_capacity(own.len());
    for c in own.chars() {
        if matches!(c, '\\' | '[' | ']' | '<') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

const LLMS_PAGE_SIZE: u32 = 500;
const LLMS_MAX_ENTRIES: usize = 5_000;
const LLMS_MAX_SCANNED: usize = 10_000;

fn retain_public_types(
    rows: &mut Vec<vyasa_db::content_models::PostRow>,
    public_types: &crate::policy::PublicTypes,
) {
    rows.retain(|p| public_types.opens(p.post_type));
}

/// Loads advertised entries ordered `page`, `post`, then public custom types
/// in pages of [`LLMS_PAGE_SIZE`] inside one `REPEATABLE READ, READ ONLY`
/// transaction so batches cannot shift, skip, or repeat rows mid-request.
/// Stops cleanly once [`LLMS_MAX_ENTRIES`] accepted entries or
/// [`LLMS_MAX_SCANNED`] candidate rows are reached.
async fn llms_entries(
    state: &AppState,
    base: &str,
    pattern: &vyasa_core::options::PermalinkPattern,
) -> Option<(Vec<vyasa_db::content_models::PostRow>, bool)> {
    let public_custom = crate::policy::PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let mut custom: Vec<String> = public_custom.slugs();
    custom.sort();

    let mut types: Vec<PostType> = vec![PostType::Page, PostType::Post];
    for slug in custom {
        if let Ok(pt) = PostType::parse(&slug) {
            if !types.contains(&pt) && public_custom.opens(pt) {
                types.push(pt);
            }
        }
    }

    let repo = vyasa_db::repo::PostsRepo::new(state.pool.clone());
    let mut tx = repo.begin_repeatable_read().await.ok()?;
    let mut out = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    'types: for post_type in types {
        let mut offset = 0u32;
        loop {
            let want = LLMS_MAX_SCANNED.saturating_sub(scanned).saturating_add(1);
            let limit = LLMS_PAGE_SIZE.min(u32::try_from(want).unwrap_or(u32::MAX));
            let filter = PostFilter {
                status: Some(PostStatus::Published),
                post_type: Some(post_type),
                limit,
                offset,
                ..PostFilter::default()
            };
            // Visibility (`all = false`) drops password-protected rows in SQL.
            let rows = vyasa_db::repo::PostsRepo::list_visible_in(&mut *tx, &filter, false, None)
                .await
                .ok()?;
            let batch_len = rows.len();
            for p in rows {
                if scanned >= LLMS_MAX_SCANNED {
                    truncated = true;
                    break 'types;
                }
                scanned += 1;
                let path = pattern.path_for(&p);
                if !advertised(&p, base, &path) {
                    continue;
                }
                if out.len() >= LLMS_MAX_ENTRIES {
                    truncated = true;
                    break 'types;
                }
                out.push(p);
            }
            if batch_len < limit as usize {
                break;
            }
            let step = u32::try_from(batch_len).unwrap_or(u32::MAX);
            offset = offset.saturating_add(step);
        }
    }
    tx.commit().await.ok()?;
    let now_public = crate::policy::PublicTypes::load(&state.plugin_surface, &state.pool).await;
    retain_public_types(&mut out, &now_public);
    Some((out, truncated))
}

/// Where a cut llms file sends its reader next. The sitemap stops at a fixed
/// number of entries too, so the note does not call it complete.
fn sitemap_note(base: &str) -> String {
    format!("More addresses may be in the sitemap, which has a limit too: {base}/sitemap.xml")
}

/// `GET /llms.txt` — the site's index for AI answer engines.
///
/// The format (llmstxt.org) is deliberately plain markdown: a name, a
/// summary, then links. Every entry link points at its `.md` mirror, so
/// a model that follows one reads clean markdown instead of themed
/// HTML. Robots already welcomes crawlers; this tells the ones that
/// *answer* where to read.
pub async fn llms_txt(State(state): State<AppState>, headers: HeaderMap) -> Response {
    use std::fmt::Write as _;
    let pattern = crate::permalinks::pattern(&state).await;
    let base = base_url(&state, &headers).await;
    let identity = state.options_service.site_identity().await.ok();
    let Some((rows, truncated)) = llms_entries(&state, &base, &pattern).await else {
        return internal();
    };
    let mut out = String::new();
    let title = identity
        .as_ref()
        .map(|i| i.title.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| base.clone());
    let _ = writeln!(out, "# {title}\n");
    if let Some(tagline) = identity
        .as_ref()
        .map(|i| i.tagline.clone())
        .filter(|t| !t.is_empty())
    {
        let _ = writeln!(out, "> {tagline}\n");
    }
    out.push_str(
        "Every link below serves clean markdown; drop the .md suffix for the themed page.\n",
    );
    // Grouped by type, pages first, then posts, then public custom types.
    let mut sections: std::collections::BTreeMap<&'static str, Vec<String>> =
        std::collections::BTreeMap::new();
    let mut defs = crate::entry_fields::Definitions::default();
    for p in &rows {
        let path = pattern.path_for(p);
        let excerpt = llms_line_text(p);
        let mut line = if excerpt.is_empty() {
            format!("- [{}]({base}{path}.md)", p.title)
        } else {
            format!("- [{}]({base}{path}.md): {excerpt}", p.title)
        };
        // Non-empty text fields, one line each, so a reader sees the
        // entry's facts without fetching it.
        for (label, value) in
            crate::entry_fields::text_values(defs.of(&state.pool, p.post_type).await, &p.meta)
        {
            let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
            let _ = write!(line, "\n  - {label}: {value}");
        }
        sections.entry(p.post_type.as_str()).or_default().push(line);
    }
    let write_section = |out: &mut String, kind: &str, lines: &[String]| {
        let heading = match kind {
            "page" => "Pages".to_owned(),
            "post" => "Posts".to_owned(),
            other => {
                let mut c = other.chars();
                c.next().map_or_else(String::new, |f| {
                    f.to_uppercase().collect::<String>() + c.as_str() + "s"
                })
            }
        };
        let _ = write!(out, "\n## {heading}\n\n{}\n", lines.join("\n"));
    };
    for first in ["page", "post"] {
        if let Some(lines) = sections.remove(first) {
            write_section(&mut out, first, &lines);
        }
    }
    for (kind, lines) in &sections {
        write_section(&mut out, kind, lines);
    }
    if truncated {
        let _ = writeln!(
            out,
            "\nTruncated after {} entries (max {LLMS_MAX_ENTRIES} listed, {LLMS_MAX_SCANNED} scanned). {}",
            rows.len(),
            sitemap_note(&base)
        );
    }
    crate::public::cacheable::cacheable(
        &headers,
        "text/plain; charset=utf-8",
        crate::public::cacheable::CRAWLER_MAX_AGE,
        out,
    )
}

/// `GET /llms-full.txt` — every readable entry's markdown in one file.
///
/// `llms.txt` is the index; this is the same set with each entry's body
/// inline, so a model reads the whole site in one fetch. Same filter as
/// the index: published, public type, not password-protected.
pub async fn llms_full_txt(State(state): State<AppState>, headers: HeaderMap) -> Response {
    use std::fmt::Write as _;
    let pattern = crate::permalinks::pattern(&state).await;
    let base = base_url(&state, &headers).await;
    let identity = state.options_service.site_identity().await.ok();
    let Some((rows, truncated)) = llms_entries(&state, &base, &pattern).await else {
        return internal();
    };
    let title = identity
        .as_ref()
        .map(|i| i.title.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| base.clone());
    let mut out = format!("# {title}\n");
    if let Some(tagline) = identity
        .as_ref()
        .map(|i| i.tagline.clone())
        .filter(|t| !t.is_empty())
    {
        let _ = write!(out, "\n> {tagline}\n");
    }
    let mut boundary = None;
    for p in &rows {
        let path = pattern.path_for(p);
        let doc: vyasa_core::BlockDocument = serde_json::from_value(p.content.clone())
            .unwrap_or_else(|_| vyasa_core::BlockDocument::new(Vec::new()));
        // Read before the text is made, so a block that opens meanwhile shortens the lifetime.
        boundary = boundary
            .into_iter()
            .chain(vyasa_themes::next_timed_boundary(&doc.blocks))
            .min();
        let body = vyasa_themes::blocks_to_markdown(&doc.blocks);
        let _ = write!(
            out,
            "\n---\n\n## {}\n\nSource: {base}{}\n\n{}\n",
            p.title,
            path,
            body.trim()
        );
    }
    if truncated {
        let _ = writeln!(
            out,
            "\n---\n\nTruncated after {} entries (max {LLMS_MAX_ENTRIES} listed, {LLMS_MAX_SCANNED} scanned). {}",
            rows.len(),
            sitemap_note(&base)
        );
    }
    crate::public::cacheable::cacheable(
        &headers,
        "text/plain; charset=utf-8",
        crate::public::cacheable::max_age_until(
            crate::public::cacheable::CRAWLER_MAX_AGE,
            boundary,
        ),
        out,
    )
}

/// `GET /indexnow.txt` — the ownership proof IndexNow pings point at
/// via `keyLocation`. 404 until the first publish mints a key.
pub async fn indexnow_key(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match state.options.get(crate::indexnow::KEY_OPTION).await {
        Ok(v) => match v.as_str().filter(|k| !k.is_empty()) {
            Some(key) => crate::public::cacheable::cacheable(
                &headers,
                "text/plain; charset=utf-8",
                crate::public::cacheable::CRAWLER_MAX_AGE,
                key.to_owned(),
            ),
            None => StatusCode::NOT_FOUND.into_response(),
        },
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

fn esc(t: &str) -> String {
    t.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn internal() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
}

#[cfg(test)]
mod tests {
    use super::kept_out_of_sitemap;
    use serde_json::json;

    const B: &str = "https://x.test";

    fn out(m: &serde_json::Value) -> bool {
        kept_out_of_sitemap(m, B, "/a")
    }

    #[test]
    fn noindex_and_canonical_elsewhere_stay_out_of_the_sitemap() {
        assert!(out(&json!({"seo_noindex": true})));
        assert!(out(&json!({"seo_canonical_path": "/docs/a"})));
        assert!(out(&json!({"seo_canonical": "https://x.test/other"})));
    }

    #[test]
    fn an_ordinary_entry_is_listed() {
        assert!(!out(&json!({})));
        assert!(!out(&json!({"seo_noindex": false})));
        assert!(!out(&json!({"seo_canonical_path": "  "})));
        assert!(!out(&json!({"seo_noindex": "yes"})));
    }

    #[test]
    fn a_self_canonical_or_one_the_head_ignores_stays_listed() {
        assert!(!out(&json!({"seo_canonical": "https://x.test/a"})));
        assert!(!out(&json!({"seo_canonical": "https://x.test/a/"})));
        assert!(!out(&json!({"seo_canonical_path": "/a"})));
        assert!(!out(&json!({"seo_canonical": "example.com/a"})));
        assert!(!out(&json!({"seo_canonical_path": "docs/a"})));
        assert!(!out(&json!({"seo_canonical_path": "//evil.test/a"})));
    }

    fn row_with_type(
        id: i64,
        post_type: vyasa_db::content_models::PostType,
    ) -> vyasa_db::content_models::PostRow {
        let now = chrono::Utc::now();
        vyasa_db::content_models::PostRow {
            id,
            post_type,
            status: vyasa_db::content_models::PostStatus::Published,
            slug: format!("s-{id}"),
            title: format!("T-{id}"),
            content: json!({}),
            layout: None,
            excerpt: None,
            author_id: 1,
            parent_id: None,
            meta: json!({}),
            published_at: Some(now),
            scheduled_for: None,
            sticky: false,
            lang: String::new(),
            translation_group: None,
            position: 0,
            path: None,
            password_hash: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn retain_public_types_keeps_builtin_and_open_types_and_drops_closed_custom_types() {
        use vyasa_db::content_models::PostType;

        let open_ty = PostType::register("llms-open-custom").expect("register open type");
        let closed_ty = PostType::register("llms-closed-custom").expect("register closed type");
        let now_public = crate::policy::PublicTypes::from_slugs([open_ty.as_str().to_owned()]);

        let mut rows = vec![
            row_with_type(1, PostType::Page),
            row_with_type(2, PostType::Post),
            row_with_type(3, PostType::Block),
            row_with_type(4, open_ty),
            row_with_type(5, closed_ty),
        ];
        super::retain_public_types(&mut rows, &now_public);
        let kept: Vec<i64> = rows.into_iter().map(|r| r.id).collect();
        assert_eq!(kept, vec![1, 2, 4]);
    }
}
