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

const SITEMAP_BATCH_SIZE: i64 = 1000;
const SITEMAP_MAX_URLS: usize = 50_000;
const SITEMAP_MAX_BYTES: usize = 50_000_000;
const SITEMAP_CACHE_TTL_SECS: u64 = 300;
const SITEMAP_CACHE_MAX_HOSTS: u64 = 8;
const SITEMAP_XML_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#;
const SITEMAP_XML_TAIL: &str = "</urlset>";

#[derive(Clone, Debug)]
struct SitemapSnapshot {
    entries: Vec<SitemapEntry>,
    chunks: Vec<SitemapChunk>,
}

/// Process-wide sitemap list cache: keeps one built snapshot per host base URL
/// for 5 minutes (capped at [`SITEMAP_CACHE_MAX_HOSTS`] hosts so arbitrary
/// `Host` headers stay bounded) and coalesces concurrent misses onto a single
/// database scan via [`crate::content_queries::BuildOnceCache`].
pub struct SitemapCache {
    inner: crate::content_queries::BuildOnceCache<std::sync::Arc<SitemapSnapshot>>,
    max_urls: usize,
    max_bytes: usize,
}

impl Default for SitemapCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SitemapCache {
    /// Builds the sitemap cache, respecting `VYASA_TESTONLY_SITEMAP_MAX_URLS`
    /// (`1..=50_000`) when set in integration tests.
    #[must_use]
    pub fn new() -> Self {
        let max_urls = std::env::var("VYASA_TESTONLY_SITEMAP_MAX_URLS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| (1..=SITEMAP_MAX_URLS).contains(&n))
            .unwrap_or(SITEMAP_MAX_URLS);
        Self::with_limits(max_urls, SITEMAP_MAX_BYTES)
    }

    #[must_use]
    fn with_limits(max_urls: usize, max_bytes: usize) -> Self {
        Self {
            inner: crate::content_queries::BuildOnceCache::new(
                moka::sync::Cache::builder()
                    .max_capacity(SITEMAP_CACHE_MAX_HOSTS)
                    .time_to_live(std::time::Duration::from_secs(SITEMAP_CACHE_TTL_SECS))
                    .build(),
            ),
            max_urls,
            max_bytes,
        }
    }

    /// Drops every cached host snapshot and blocks any overlapping rebuild from
    /// storing stale entries.
    pub fn invalidate(&self) {
        self.inner.forget();
    }

    async fn get_or_load(
        &self,
        state: &AppState,
        base: &str,
    ) -> Result<std::sync::Arc<SitemapSnapshot>, String> {
        self.get_or_build_with(base, || load_sitemap_entries(state, base))
            .await
    }

    async fn get_or_build_with<F, Fut>(
        &self,
        base: &str,
        load: F,
    ) -> Result<std::sync::Arc<SitemapSnapshot>, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Vec<SitemapEntry>, String>>,
    {
        let max_urls = self.max_urls;
        let max_bytes = self.max_bytes;
        self.inner
            .get_or_build(base, || async move {
                let entries = load().await?;
                let chunks = partition_sitemap_chunks(&entries, max_urls, max_bytes);
                Ok(std::sync::Arc::new(SitemapSnapshot { entries, chunks }))
            })
            .await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SitemapEntry {
    loc: String,
    lastmod: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SitemapChunk {
    start: usize,
    end: usize,
    lastmod: Option<String>,
}

fn entry_xml_bytes(e: &SitemapEntry) -> usize {
    // `<url><loc>` + `</loc>` + `</url>` = 22 bytes; optional `<lastmod>` + `</lastmod>` = 19 bytes.
    22 + esc(&e.loc).len() + e.lastmod.as_ref().map_or(0, |d| 19 + d.len())
}

fn partition_sitemap_chunks(
    entries: &[SitemapEntry],
    max_urls: usize,
    max_bytes: usize,
) -> Vec<SitemapChunk> {
    let overhead = SITEMAP_XML_HEAD.len() + SITEMAP_XML_TAIL.len();
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut cur_bytes = overhead;
    let mut cur_lastmod: Option<String> = None;

    for (i, e) in entries.iter().enumerate() {
        let item_bytes = entry_xml_bytes(e);
        let cur_count = i - start;
        if cur_count > 0 && (cur_count >= max_urls || cur_bytes + item_bytes > max_bytes) {
            chunks.push(SitemapChunk {
                start,
                end: i,
                lastmod: cur_lastmod.take(),
            });
            start = i;
            cur_bytes = overhead;
        }
        cur_bytes += item_bytes;
        if let Some(d) = &e.lastmod {
            if cur_lastmod.as_ref().is_none_or(|cur| d > cur) {
                cur_lastmod = Some(d.clone());
            }
        }
    }
    if start < entries.len() || chunks.is_empty() {
        chunks.push(SitemapChunk {
            start,
            end: entries.len(),
            lastmod: cur_lastmod,
        });
    }
    chunks
}

fn render_urlset(entries: &[SitemapEntry]) -> String {
    use std::fmt::Write as _;
    let mut xml = String::from(SITEMAP_XML_HEAD);
    for e in entries {
        xml.push_str("<url><loc>");
        xml.push_str(&esc(&e.loc));
        xml.push_str("</loc>");
        if let Some(d) = &e.lastmod {
            let _ = write!(xml, "<lastmod>{d}</lastmod>");
        }
        xml.push_str("</url>");
    }
    xml.push_str(SITEMAP_XML_TAIL);
    xml
}

fn render_sitemap_index(base: &str, chunks: &[SitemapChunk]) -> String {
    use std::fmt::Write as _;
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">"#,
    );
    for (idx, chunk) in chunks.iter().enumerate() {
        xml.push_str("<sitemap><loc>");
        let _ = write!(xml, "{}/sitemap-{}.xml", esc(base), idx + 1);
        xml.push_str("</loc>");
        if let Some(d) = &chunk.lastmod {
            let _ = write!(xml, "<lastmod>{d}</lastmod>");
        }
        xml.push_str("</sitemap>");
    }
    xml.push_str("</sitemapindex>");
    xml
}

/// Parses `sitemap-<n>.xml` (`n >= 1`, no leading zero).
pub(crate) fn parse_sitemap_part(slug: &str) -> Option<usize> {
    let num = slug.strip_prefix("sitemap-")?.strip_suffix(".xml")?;
    if num.is_empty() || num.starts_with('0') || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num.parse::<usize>().ok().filter(|&n| n >= 1)
}

async fn load_sitemap_entries(state: &AppState, base: &str) -> Result<Vec<SitemapEntry>, String> {
    let pattern = crate::permalinks::pattern(state).await;
    let public_custom = crate::policy::PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let repo = vyasa_db::repo::PostsRepo::new(state.pool.clone());
    let mut tx = repo
        .begin_repeatable_read()
        .await
        .map_err(|e| e.to_string())?;

    let mut after_id = 0i64;
    let mut home_lastmod: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut type_newest: std::collections::BTreeMap<String, chrono::DateTime<chrono::Utc>> =
        std::collections::BTreeMap::new();
    let mut item_entries = Vec::new();

    loop {
        let batch = vyasa_db::repo::PostsRepo::published_sitemap_candidates_in(
            &mut *tx,
            after_id,
            SITEMAP_BATCH_SIZE,
        )
        .await
        .map_err(|e| e.to_string())?;
        let batch_len = batch.len();
        let Some(last) = batch.last() else {
            break;
        };
        after_id = last.id;

        for row in batch {
            if !public_custom.opens(row.post_type) {
                continue;
            }
            type_newest
                .entry(row.post_type.as_str().to_owned())
                .and_modify(|cur| {
                    if row.updated_at > *cur {
                        *cur = row.updated_at;
                    }
                })
                .or_insert(row.updated_at);
            home_lastmod = Some(home_lastmod.map_or(row.updated_at, |cur| cur.max(row.updated_at)));
            let path = pattern.path_for_sitemap(&row);
            if kept_out_of_sitemap(&row.meta, base, &path) {
                continue;
            }
            item_entries.push(SitemapEntry {
                loc: format!("{base}{path}"),
                lastmod: Some(row.updated_at.format("%Y-%m-%d").to_string()),
            });
        }

        if i64::try_from(batch_len).unwrap_or(i64::MAX) < SITEMAP_BATCH_SIZE {
            break;
        }
    }
    let _ = tx.commit().await;

    let mut all = Vec::with_capacity(1 + item_entries.len());
    all.push(SitemapEntry {
        loc: format!("{base}/"),
        lastmod: home_lastmod.map(|dt| dt.format("%Y-%m-%d").to_string()),
    });

    for decl in crate::entry_fields::served_types(&state.plugin_surface, &state.pool).await {
        if !decl.public || !decl.has_archive || decl.hierarchical {
            continue;
        }
        let Some(newest) = type_newest.get(&decl.slug) else {
            continue;
        };
        if state
            .posts
            .get_by_slug(PostType::Page, &decl.base)
            .await
            .is_ok()
        {
            continue;
        }
        all.push(SitemapEntry {
            loc: format!("{base}{}", decl.archive_path()),
            lastmod: Some(newest.format("%Y-%m-%d").to_string()),
        });
    }

    all.extend(item_entries);
    Ok(all)
}

/// `GET /sitemap.xml` — all published public entries (or a sitemap index
/// past 50,000 URLs or 50 MB).
pub async fn sitemap(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let base = base_url(&state, &headers).await;
    let Ok(snapshot) = state.sitemap_cache.get_or_load(&state, &base).await else {
        return internal();
    };
    let xml = if snapshot.chunks.len() == 1 {
        render_urlset(&snapshot.entries)
    } else {
        render_sitemap_index(&base, &snapshot.chunks)
    };
    crate::public::cacheable::cacheable(
        &headers,
        "application/xml; charset=utf-8",
        crate::public::cacheable::CRAWLER_MAX_AGE,
        xml,
    )
}

/// `GET /sitemap-{n}.xml` — one shard when `/sitemap.xml` is an index.
pub async fn sitemap_part(
    State(state): State<AppState>,
    headers: HeaderMap,
    part: usize,
) -> Response {
    let base = base_url(&state, &headers).await;
    let Ok(snapshot) = state.sitemap_cache.get_or_load(&state, &base).await else {
        return internal();
    };
    let Some(chunk) = (snapshot.chunks.len() > 1)
        .then(|| part.checked_sub(1).and_then(|i| snapshot.chunks.get(i)))
        .flatten()
    else {
        return crate::public::errors::not_found_themed(&state).await;
    };
    crate::public::cacheable::cacheable(
        &headers,
        "application/xml; charset=utf-8",
        crate::public::cacheable::CRAWLER_MAX_AGE,
        render_urlset(&snapshot.entries[chunk.start..chunk.end]),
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
        let excerpt = p.excerpt.as_deref().unwrap_or("").trim().to_owned();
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

    #[test]
    fn sitemap_chunks_split_on_url_and_byte_limits_and_build_valid_index() {
        use super::{partition_sitemap_chunks, render_sitemap_index, render_urlset, SitemapEntry};

        let entries: Vec<SitemapEntry> = (1..=5)
            .map(|i| SitemapEntry {
                loc: format!("https://x.test/p/{i}"),
                lastmod: Some(format!("2026-12-0{i}")),
            })
            .collect();

        let by_url = partition_sitemap_chunks(&entries, 2, 10_000);
        assert_eq!(by_url.len(), 3);
        assert_eq!((by_url[0].start, by_url[0].end), (0, 2));
        assert_eq!(by_url[0].lastmod.as_deref(), Some("2026-12-02"));
        assert_eq!((by_url[2].start, by_url[2].end), (4, 5));

        let idx = render_sitemap_index("https://x.test", &by_url);
        assert!(idx.contains("<sitemapindex "));
        assert!(idx.contains("https://x.test/sitemap-1.xml"));
        assert!(idx.contains("https://x.test/sitemap-3.xml"));

        let part1 = render_urlset(&entries[by_url[0].start..by_url[0].end]);
        assert!(part1.contains("https://x.test/p/1"));
        assert!(part1.contains("https://x.test/p/2"));
        assert!(!part1.contains("https://x.test/p/3"));

        // Byte-size cap forces a split even when URL limit is larger.
        let one_item_xml_overhead = super::SITEMAP_XML_HEAD.len()
            + super::SITEMAP_XML_TAIL.len()
            + super::entry_xml_bytes(&entries[0])
            + 5;
        let by_bytes = partition_sitemap_chunks(&entries, 100, one_item_xml_overhead);
        assert_eq!(by_bytes.len(), 5);
        for chunk in &by_bytes {
            let xml = render_urlset(&entries[chunk.start..chunk.end]);
            assert!(xml.len() <= one_item_xml_overhead, "{} bytes", xml.len());
        }
    }

    #[test]
    fn parse_sitemap_part_accepts_only_canonical_positive_numbers() {
        use super::parse_sitemap_part;

        assert_eq!(parse_sitemap_part("sitemap-1.xml"), Some(1));
        assert_eq!(parse_sitemap_part("sitemap-42.xml"), Some(42));
        assert_eq!(parse_sitemap_part("sitemap-0.xml"), None);
        assert_eq!(parse_sitemap_part("sitemap-01.xml"), None);
        assert_eq!(parse_sitemap_part("sitemap-.xml"), None);
        assert_eq!(parse_sitemap_part("sitemap-x.xml"), None);
        assert_eq!(parse_sitemap_part("sitemap.xml"), None);
    }

    #[tokio::test]
    async fn sitemap_cache_coalesces_concurrent_misses_and_serves_hits() {
        use super::{SitemapCache, SitemapEntry};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let cache = Arc::new(SitemapCache::with_limits(10, 100_000));
        let builds = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let gate = Arc::new(tokio::sync::Notify::new());

        let c1 = Arc::clone(&cache);
        let b1 = Arc::clone(&builds);
        let e1 = Arc::clone(&entered);
        let g1 = Arc::clone(&gate);
        let t1 = tokio::spawn(async move {
            c1.get_or_build_with("https://a.test", || async move {
                b1.fetch_add(1, Ordering::SeqCst);
                e1.notify_one();
                g1.notified().await;
                Ok(vec![SitemapEntry {
                    loc: "https://a.test/".to_owned(),
                    lastmod: None,
                }])
            })
            .await
        });

        entered.notified().await;
        let c2 = Arc::clone(&cache);
        let b2 = Arc::clone(&builds);
        let t2 = tokio::spawn(async move {
            c2.get_or_build_with("https://a.test", || async move {
                b2.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            })
            .await
        });

        tokio::task::yield_now().await;
        gate.notify_waiters();
        let (r1, r2) = tokio::join!(t1, t2);
        assert_eq!(r1.unwrap().unwrap().entries.len(), 1);
        assert_eq!(r2.unwrap().unwrap().entries.len(), 1);
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        // Subsequent lookup within TTL reuses the cached snapshot.
        let r3 = cache
            .get_or_build_with("https://a.test", || async {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok(Vec::new())
            })
            .await
            .unwrap();
        assert_eq!(r3.entries.len(), 1);
        assert_eq!(builds.load(Ordering::SeqCst), 1);

        cache.invalidate();
        let r4 = cache
            .get_or_build_with("https://a.test", || async {
                builds.fetch_add(1, Ordering::SeqCst);
                Ok(vec![SitemapEntry {
                    loc: "https://a.test/rebuilt".to_owned(),
                    lastmod: None,
                }])
            })
            .await
            .unwrap();
        assert_eq!(r4.entries[0].loc, "https://a.test/rebuilt");
        assert_eq!(builds.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn sitemap_cache_isolates_hosts_and_bounds_distinct_hosts() {
        use super::{SitemapCache, SitemapEntry, SITEMAP_CACHE_MAX_HOSTS};

        let cache = SitemapCache::with_limits(10, 100_000);
        for i in 0..20usize {
            let host = format!("https://h{i}.test");
            let snap = cache
                .get_or_build_with(&host, || {
                    let h = host.clone();
                    async move {
                        Ok(vec![SitemapEntry {
                            loc: format!("{h}/only-here"),
                            lastmod: None,
                        }])
                    }
                })
                .await
                .unwrap();
            assert_eq!(snap.entries[0].loc, format!("{host}/only-here"));
        }
        assert!(
            cache.inner.entry_count() <= SITEMAP_CACHE_MAX_HOSTS,
            "entry count {} exceeded cap {}",
            cache.inner.entry_count(),
            SITEMAP_CACHE_MAX_HOSTS
        );
    }
}
