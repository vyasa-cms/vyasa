//! SEO plumbing the editors lean on: redirects written when a live
//! entry's address changes, outbound link checks, and the signals the
//! sidebar shows (inbound links, keyphrase rivals).

use serde::Serialize;
use sqlx::PgPool;
use vyasa_common::AppError;
#[cfg(test)]
use vyasa_db::content_models::PostType;
use vyasa_db::content_models::{PostRow, PostStatus};

/// The public path of an entry.
#[cfg(test)]
#[must_use]
pub fn public_path(post_type: &PostType, slug: &str) -> String {
    match post_type {
        PostType::Page => format!("/{slug}"),
        PostType::Custom(t) => format!("/{t}/{slug}"),
        _ => format!("/post/{slug}"),
    }
}

/// Where a path redirects to, if anywhere.
///
/// # Errors
/// [`AppError::Db`] on failure.
pub async fn redirect_for(pool: &PgPool, path: &str) -> Result<Option<String>, AppError> {
    sqlx::query_scalar::<_, String>("SELECT to_path FROM redirects WHERE from_path = $1")
        .bind(path)
        .fetch_optional(pool)
        .await
        .map_err(|e| AppError::db(format!("redirect lookup: {e}")))
}

/// Records `from → to`, and removes any redirect that pointed at `from`
/// the other way, so a rename and a rename back never loop. Redirects
/// that pointed at `from` now point at `to` (chains are collapsed).
///
/// # Errors
/// [`AppError::Db`] on failure.
pub async fn add_redirect(pool: &PgPool, from: &str, to: &str) -> Result<(), AppError> {
    if from == to || from == "/" {
        return Ok(());
    }
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| AppError::db(format!("redirect: {e}")))?;
    sqlx::query("DELETE FROM redirects WHERE from_path = $1")
        .bind(to)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::db(format!("redirect: {e}")))?;
    sqlx::query("UPDATE redirects SET to_path = $2 WHERE to_path = $1")
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await
        .map_err(|e| AppError::db(format!("redirect: {e}")))?;
    sqlx::query(
        "INSERT INTO redirects (from_path, to_path) VALUES ($1, $2)
         ON CONFLICT (from_path) DO UPDATE SET to_path = EXCLUDED.to_path",
    )
    .bind(from)
    .bind(to)
    .execute(&mut *tx)
    .await
    .map_err(|e| AppError::db(format!("redirect: {e}")))?;
    tx.commit()
        .await
        .map_err(|e| AppError::db(format!("redirect: {e}")))
}

/// One redirect, as listed.
#[derive(Serialize, utoipa::ToSchema, sqlx::FromRow)]
pub struct Redirect {
    /// Old path.
    pub from_path: String,
    /// Where it goes.
    pub to_path: String,
    /// When it was written.
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Most redirects one page of the list holds (and the default page size).
pub const REDIRECTS_PAGE_MAX: i64 = 500;

/// One page of redirects, newest first (ties by path, so pages never
/// overlap), and how many there are in all.
///
/// # Errors
/// [`AppError::Db`] on failure.
pub async fn list_redirects(
    pool: &PgPool,
    limit: i64,
    offset: i64,
) -> Result<(Vec<Redirect>, i64), AppError> {
    let rows = sqlx::query_as::<_, Redirect>(
        "SELECT from_path, to_path, created_at FROM redirects
         ORDER BY created_at DESC, from_path LIMIT $1 OFFSET $2",
    )
    .bind(limit.clamp(1, REDIRECTS_PAGE_MAX))
    .bind(offset.max(0))
    .fetch_all(pool)
    .await
    .map_err(|e| AppError::db(format!("redirects: {e}")))?;
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM redirects")
        .fetch_one(pool)
        .await
        .map_err(|e| AppError::db(format!("redirects: {e}")))?;
    Ok((rows, total))
}

/// Removes one redirect. `Ok(false)` when there was none.
///
/// # Errors
/// [`AppError::Db`] on failure.
pub async fn delete_redirect(pool: &PgPool, from: &str) -> Result<bool, AppError> {
    let done = sqlx::query("DELETE FROM redirects WHERE from_path = $1")
        .bind(from)
        .execute(pool)
        .await
        .map_err(|e| AppError::db(format!("redirect: {e}")))?;
    Ok(done.rows_affected() > 0)
}

/// Every `href` in an entry's inline fields.
#[must_use]
pub fn hrefs_of(post: &PostRow) -> Vec<String> {
    fn walk(blocks: &[vyasa_core::block::Block], out: &mut Vec<String>) {
        for b in blocks {
            for field in ["text", "summary", "caption", "title"] {
                if let Some(t) = b.attrs.get(field).and_then(serde_json::Value::as_str) {
                    let mut rest = t;
                    while let Some(i) = rest.find("href=\"") {
                        rest = &rest[i + 6..];
                        if let Some(end) = rest.find('"') {
                            out.push(rest[..end].replace("&amp;", "&"));
                            rest = &rest[end..];
                        }
                    }
                }
            }
            if b.kind == vyasa_core::block::BlockKind::Button {
                if let Some(h) = b.attrs.get("href").and_then(serde_json::Value::as_str) {
                    out.push(h.to_owned());
                }
            }
            walk(&b.children, out);
        }
    }
    let mut out = Vec::new();
    if let Ok(doc) = serde_json::from_value::<vyasa_core::BlockDocument>(post.content.clone()) {
        walk(&doc.blocks, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// One outbound link that did not answer well.
#[derive(Serialize, serde::Deserialize, Clone, utoipa::ToSchema)]
pub struct BrokenLink {
    /// The address as written.
    pub url: String,
    /// HTTP status, or 0 when the host did not answer.
    pub status: u16,
}

/// The stored result of the last check.
#[derive(Serialize, utoipa::ToSchema)]
pub struct LinkCheck {
    /// When the links were last fetched.
    pub checked_at: chrono::DateTime<chrono::Utc>,
    /// Links that did not answer 2xx/3xx.
    pub broken: Vec<BrokenLink>,
    /// How many outbound links were checked.
    pub checked: usize,
}

const MAX_LINKS_PER_POST: usize = 60;

/// Redirect hops the link checker follows before calling a link broken.
const MAX_LINK_REDIRECTS: usize = 5;

/// The link checker's client: guarded, because the links come from post
/// content any author writes, and a "link" to `http://169.254.169.254/` or
/// to a name resolving to the server's own network must not become a
/// request from inside it — on the first hop or any redirect after.
fn link_check_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        crate::net_guard::guarded_builder(MAX_LINK_REDIRECTS)
            .timeout(std::time::Duration::from_secs(8))
            .user_agent("Mozilla/5.0 (compatible; Vyasa link check)")
            .build()
            .unwrap_or_default()
    })
}

/// Status of one outbound link, 0 when it could not (or may not) be
/// fetched.
async fn link_status(client: &reqwest::Client, raw: &str) -> u16 {
    let Ok(url) = url::Url::parse(raw) else {
        return 0;
    };
    // IP-literal hosts never reach the guarded resolver; check them here.
    if !crate::net_guard::url_allowed(&url) {
        return 0;
    }
    match client.head(url.clone()).send().await {
        Ok(r) if r.status().as_u16() == 405 || r.status().as_u16() == 403 => {
            // Some hosts refuse HEAD; ask properly before judging.
            client
                .get(url)
                .send()
                .await
                .map_or(0, |r| r.status().as_u16())
        }
        Ok(r) => r.status().as_u16(),
        Err(_) => 0,
    }
}

/// Fetches every external link in an entry and records what is broken.
///
/// Internal paths are not fetched: the site knows its own routes, and
/// checking them from inside would only measure the server against
/// itself.
///
/// # Errors
/// [`AppError::Db`] on failure to store the result.
pub async fn check_links(pool: &PgPool, post: &PostRow) -> Result<LinkCheck, AppError> {
    let client = link_check_client();
    let external: Vec<String> = hrefs_of(post)
        .into_iter()
        .filter(|h| h.starts_with("https://") || h.starts_with("http://"))
        .take(MAX_LINKS_PER_POST)
        .collect();
    let mut broken = Vec::new();
    for url in &external {
        let status = link_status(client, url).await;
        if !(200..400).contains(&status) {
            broken.push(BrokenLink {
                url: url.clone(),
                status,
            });
        }
    }
    let now = chrono::Utc::now();
    sqlx::query(
        "INSERT INTO link_checks (post_id, checked_at, broken) VALUES ($1, $2, $3)
         ON CONFLICT (post_id) DO UPDATE SET checked_at = EXCLUDED.checked_at, broken = EXCLUDED.broken",
    )
    .bind(post.id)
    .bind(now)
    .bind(serde_json::to_value(&broken).unwrap_or_default())
    .execute(pool)
    .await
    .map_err(|e| AppError::db(format!("link check: {e}")))?;
    Ok(LinkCheck {
        checked_at: now,
        broken,
        checked: external.len(),
    })
}

/// The stored result for an entry, if it has been checked.
///
/// # Errors
/// [`AppError::Db`] on failure.
pub async fn last_check(pool: &PgPool, post_id: i64) -> Result<Option<LinkCheck>, AppError> {
    let row = sqlx::query_as::<_, (chrono::DateTime<chrono::Utc>, serde_json::Value)>(
        "SELECT checked_at, broken FROM link_checks WHERE post_id = $1",
    )
    .bind(post_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| AppError::db(format!("link check: {e}")))?;
    Ok(row.map(|(checked_at, broken)| {
        let broken: Vec<BrokenLink> = serde_json::from_value(broken).unwrap_or_default();
        LinkCheck {
            checked_at,
            checked: 0,
            broken,
        }
    }))
}

/// How many published entries carry a broken outbound link.
///
/// # Errors
/// [`AppError::Db`] on failure.
pub async fn posts_with_broken_links(pool: &PgPool) -> Result<i64, AppError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM link_checks c JOIN posts p ON p.id = c.post_id
         WHERE p.status = 'published' AND jsonb_array_length(c.broken) > 0",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| AppError::db(format!("link checks: {e}")))
}

/// The nightly sweep: the published entries checked longest ago (or
/// never), a batch at a time, so a large site is covered over a few
/// nights without hammering anyone's server in one go.
pub async fn sweep_once(pool: &PgPool, batch: i64) -> usize {
    let ids: Vec<i64> = sqlx::query_scalar::<_, i64>(
        "SELECT p.id FROM posts p LEFT JOIN link_checks c ON c.post_id = p.id
         WHERE p.status = 'published' AND (c.checked_at IS NULL OR c.checked_at < now() - interval '1 day')
         ORDER BY c.checked_at ASC NULLS FIRST LIMIT $1",
    )
    .bind(batch)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let repo = vyasa_db::repo::PostsRepo::new(pool.clone());
    let mut done = 0;
    for id in ids {
        if let Ok(post) = repo.get(id).await {
            if check_links(pool, &post).await.is_ok() {
                done += 1;
            }
        }
    }
    done
}

/// Spawns the sweep: once an hour it checks a batch of entries whose
/// last check is a day old or older.
///
/// `_client` is ignored: link checks always use the SSRF-guarded client
/// (see `link_check_client`), whatever the caller passes. The parameter
/// stays only so the composition root need not change in step.
pub fn spawn_sweep(pool: PgPool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_hours(1));
        loop {
            interval.tick().await;
            let n = sweep_once(&pool, 25).await;
            if n > 0 {
                tracing::info!("link sweep checked {n} entries");
            }
        }
    })
}

/// What the sidebar shows about an entry's place on the site.
#[derive(Serialize, utoipa::ToSchema)]
pub struct SeoSignals {
    /// Published entries that link to this one.
    pub inbound_links: i64,
    /// Published entries that target the same keyphrase.
    pub keyphrase_rivals: Vec<Rival>,
    /// Old addresses that redirect here.
    pub redirects_here: Vec<String>,
}

/// Another entry competing for the same keyphrase.
#[derive(Serialize, utoipa::ToSchema)]
pub struct Rival {
    /// Entry id, as a string.
    pub id: String,
    /// Its title.
    pub title: String,
}

/// # Errors
/// [`AppError::Db`] on failure.
pub async fn signals(
    pool: &PgPool,
    post: &PostRow,
    site_url: Option<&str>,
) -> Result<SeoSignals, AppError> {
    let pattern =
        vyasa_core::options::OptionsService::new(vyasa_db::repo::OptionsRepo::new(pool.clone()))
            .permalink_pattern()
            .await?;
    let path = pattern.path_for(post);
    let like = |needle: String| format!("%{}%", needle.replace('\\', "\\\\").replace('%', "\\%"));
    // A link written as an absolute URL to this site counts too.
    let absolute = site_url
        .map(|u| u.trim_end_matches('/'))
        .filter(|u| !u.is_empty())
        .map_or_else(
            || like(format!("href=\"{path}\"")),
            |u| like(format!("href=\"{u}{path}\"")),
        );
    let inbound_links = sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM posts WHERE status = 'published' AND id <> $1
         AND (content::text LIKE $2 OR content::text LIKE $3)",
    )
    .bind(post.id)
    .bind(like(format!("href=\"{path}\"")))
    .bind(absolute)
    .fetch_one(pool)
    .await
    .map_err(|e| AppError::db(format!("inbound links: {e}")))?;
    let keyphrase = post
        .meta
        .get("seo_keyphrase")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let keyphrase_rivals = match keyphrase {
        None => Vec::new(),
        Some(k) => sqlx::query_as::<_, (i64, String)>(
            "SELECT id, title FROM posts WHERE status = 'published' AND id <> $1
             AND lower(meta->>'seo_keyphrase') = lower($2) LIMIT 10",
        )
        .bind(post.id)
        .bind(k)
        .fetch_all(pool)
        .await
        .map_err(|e| AppError::db(format!("keyphrase rivals: {e}")))?
        .into_iter()
        .map(|(id, title)| Rival {
            id: id.to_string(),
            title,
        })
        .collect(),
    };
    let redirects_here =
        sqlx::query_scalar::<_, String>("SELECT from_path FROM redirects WHERE to_path = $1")
            .bind(&path)
            .fetch_all(pool)
            .await
            .map_err(|e| AppError::db(format!("redirects: {e}")))?;
    Ok(SeoSignals {
        inbound_links,
        keyphrase_rivals,
        redirects_here,
    })
}

/// `Article` plus a richer type when the author chose one, built from
/// the blocks: HowTo from the first ordered list, Product from the price
/// fields. Questions are not here: they join the page's one `FAQPage`
/// (see [`faq_pairs`]).
#[must_use]
pub fn structured_data(post: &PostRow, url: &str) -> Option<serde_json::Value> {
    let kind = post
        .meta
        .get("schema_type")
        .and_then(serde_json::Value::as_str)?;
    let doc = serde_json::from_value::<vyasa_core::BlockDocument>(post.content.clone()).ok()?;
    let text = |v: Option<&serde_json::Value>| -> String {
        strip_tags(v.and_then(serde_json::Value::as_str).unwrap_or(""))
    };
    match kind {
        "howto" => {
            // A closed timed block's steps are not on the page; an open one
            // is only a wrapper round its list or its items.
            let open = vyasa_themes::blocks_open_now(&doc.blocks);
            let list = through_timed(&open).into_iter().find(|b| {
                b.kind == vyasa_core::block::BlockKind::List
                    && b.attrs.get("ordered").and_then(serde_json::Value::as_bool) == Some(true)
            })?;
            let steps: Vec<serde_json::Value> = through_timed(&list.children)
                .into_iter()
                .map(|c| text(c.attrs.get("text")))
                .filter(|t| !t.is_empty())
                .enumerate()
                .map(|(i, t)| serde_json::json!({"@type": "HowToStep", "position": i + 1, "text": t}))
                .collect();
            if steps.is_empty() {
                return None;
            }
            Some(serde_json::json!({
                "@context": "https://schema.org",
                "@type": "HowTo",
                "name": post.title,
                "step": steps,
            }))
        }
        "product" => {
            let price = post
                .meta
                .get("product_price")
                .and_then(serde_json::Value::as_str)?;
            let currency = post
                .meta
                .get("product_currency")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("USD");
            Some(serde_json::json!({
                "@context": "https://schema.org",
                "@type": "Product",
                "name": post.title,
                "url": url,
                "offers": {
                    "@type": "Offer", "price": price, "priceCurrency": currency,
                    "availability": "https://schema.org/InStock", "url": url
                }
            }))
        }
        _ => None,
    }
}

/// The entry's questions and answers for the page's `FAQPage`: every FAQ
/// group (a `group` with the role `faq`), and every details block when the
/// author chose the FAQ schema type. A details block is otherwise only
/// something to unfold. Blocks outside their time window are left out, as
/// they are on the page. `blocks` is the entry's content as the page shows
/// it, with patterns and other references already filled in.
#[must_use]
pub fn faq_pairs(post: &PostRow, blocks: &[vyasa_core::block::Block]) -> Vec<(String, String)> {
    let whole_post = post
        .meta
        .get("schema_type")
        .and_then(serde_json::Value::as_str)
        == Some("faq");
    let mut out = Vec::new();
    collect_faq(&vyasa_themes::blocks_open_now(blocks), whole_post, &mut out);
    out
}

/// `blocks`, with each timed wrapper replaced by what it holds.
fn through_timed(blocks: &[vyasa_core::block::Block]) -> Vec<&vyasa_core::block::Block> {
    let mut out = Vec::new();
    for b in blocks {
        if b.kind == vyasa_core::block::BlockKind::Timed {
            out.extend(through_timed(&b.children));
        } else {
            out.push(b);
        }
    }
    out
}

/// Walks `blocks` for [`faq_pairs`]; `in_faq` says whether a details block
/// here is a question.
fn collect_faq(blocks: &[vyasa_core::block::Block], in_faq: bool, out: &mut Vec<(String, String)>) {
    use vyasa_core::block::BlockKind;
    let text = |v: Option<&serde_json::Value>| {
        strip_tags(v.and_then(serde_json::Value::as_str).unwrap_or(""))
    };
    for b in blocks {
        if in_faq && b.kind == BlockKind::Details {
            let q = text(b.attrs.get("summary"));
            // Every visible word below the question, however deeply nested.
            let a = b
                .children
                .iter()
                .map(vyasa_core::aeo::block_text)
                .collect::<Vec<_>>()
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !q.is_empty() && !a.is_empty() {
                out.push((q, a));
            }
        }
        let faq_group = b.kind == BlockKind::Group
            && b.attrs.get("role").and_then(serde_json::Value::as_str) == Some("faq");
        collect_faq(&b.children, in_faq || faq_group, out);
    }
}

/// Inline HTML as plain words, for structured data and excerpts.
#[must_use]
pub fn strip_tags(html: &str) -> String {
    vyasa_themes::strip_inline_html(html)
}

/// Whether a stored status belongs to a live entry.
#[must_use]
pub fn is_live(status: PostStatus) -> bool {
    matches!(
        status,
        PostStatus::Published | PostStatus::Scheduled | PostStatus::Private
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(content: serde_json::Value, meta: serde_json::Value) -> PostRow {
        PostRow {
            id: 1,
            post_type: PostType::Post,
            status: PostStatus::Published,
            slug: "hello".into(),
            title: "Hello".into(),
            content,
            layout: None,
            excerpt: None,
            author_id: 1,
            parent_id: None,
            meta,
            password_hash: None,
            published_at: None,
            scheduled_for: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            sticky: false,
            lang: String::new(),
            translation_group: None,
            path: None,
            position: 0,
        }
    }

    #[test]
    fn public_paths_follow_the_type() {
        assert_eq!(public_path(&PostType::Post, "a"), "/post/a");
        assert_eq!(public_path(&PostType::Page, "a"), "/a");
        assert_eq!(public_path(&PostType::Custom("book"), "a"), "/book/a");
    }

    #[test]
    fn hrefs_come_from_every_inline_field_and_buttons() {
        let p = post(
            serde_json::json!({"schema_version": 1, "blocks": [
                {"kind": "paragraph", "attrs": {"text": "See <a href=\"https://a.example/x?a=1&amp;b=2\">this</a> and <a href=\"/post/other\">that</a>"}},
                {"kind": "buttons", "children": [{"kind": "button", "attrs": {"label": "Go", "href": "https://b.example/"}}]},
                {"kind": "details", "attrs": {"summary": "<a href=\"https://a.example/x?a=1&amp;b=2\">dup</a>"}, "children": []}
            ]}),
            serde_json::json!({}),
        );
        assert_eq!(
            hrefs_of(&p),
            vec![
                "/post/other",
                "https://a.example/x?a=1&b=2",
                "https://b.example/"
            ]
        );
    }

    #[test]
    fn structured_data_is_built_from_the_blocks() {
        let faq = post(
            serde_json::json!({"schema_version": 1, "blocks": [
                {"kind": "details", "attrs": {"summary": "Why?"}, "children": [{"kind": "paragraph", "attrs": {"text": "Because <b>so</b>."}}]}
            ]}),
            serde_json::json!({"schema_type": "faq"}),
        );
        assert_eq!(pairs(&faq), [("Why?".to_owned(), "Because so.".to_owned())]);
        // The page writes the questions once; the head must not do it too.
        assert!(structured_data(&faq, "u").is_none());

        let howto = post(
            serde_json::json!({"schema_version": 1, "blocks": [
                {"kind": "list", "attrs": {"ordered": true}, "children": [
                    {"kind": "paragraph", "attrs": {"text": "First"}}, {"kind": "paragraph", "attrs": {"text": "Second"}}]}
            ]}),
            serde_json::json!({"schema_type": "howto"}),
        );
        let doc = structured_data(&howto, "u").expect("howto");
        assert_eq!(doc["step"][1]["position"], 2);

        let product = post(
            serde_json::json!({"schema_version": 1, "blocks": []}),
            serde_json::json!({"schema_type": "product", "product_price": "12.50", "product_currency": "EUR"}),
        );
        let doc = structured_data(&product, "u").expect("product");
        assert_eq!(doc["offers"]["priceCurrency"], "EUR");

        // A type with nothing to say says nothing, rather than an empty document.
        let empty = post(
            serde_json::json!({"schema_version": 1, "blocks": []}),
            serde_json::json!({"schema_type": "faq"}),
        );
        assert!(structured_data(&empty, "u").is_none());
        assert!(pairs(&empty).is_empty());
        let plain = post(
            serde_json::json!({"schema_version": 1, "blocks": []}),
            serde_json::json!({}),
        );
        assert!(structured_data(&plain, "u").is_none());
    }

    fn details(q: &str, a: &str) -> serde_json::Value {
        serde_json::json!({"kind": "details", "attrs": {"summary": q}, "children": [
            {"kind": "paragraph", "attrs": {"text": a}}]})
    }

    fn pairs(post: &PostRow) -> Vec<(String, String)> {
        let doc: vyasa_core::BlockDocument = serde_json::from_value(post.content.clone())
            .unwrap_or_else(|_| vyasa_core::BlockDocument::new(Vec::new()));
        faq_pairs(post, &doc.blocks)
    }

    fn asked(blocks: &serde_json::Value, meta: serde_json::Value) -> Vec<String> {
        let post = post(
            serde_json::json!({"schema_version": 1, "blocks": blocks}),
            meta,
        );
        pairs(&post).into_iter().map(|(q, _)| q).collect()
    }

    #[test]
    fn a_details_block_outside_a_faq_is_no_question() {
        let blocks = serde_json::json!([
            details("Spoiler", "The butler."),
            {"kind": "group", "attrs": {"role": "faq"}, "children": [details("Why?", "So.")]},
            {"kind": "group", "attrs": {}, "children": [details("Aside", "More.")]},
        ]);
        assert_eq!(asked(&blocks, serde_json::json!({})), ["Why?"]);
        // The author's choice of the FAQ type covers the whole post.
        assert_eq!(
            asked(&blocks, serde_json::json!({"schema_type": "faq"})),
            ["Spoiler", "Why?", "Aside"]
        );
    }

    #[test]
    fn a_how_to_post_keeps_its_steps_beside_the_faq() {
        let post = post(
            serde_json::json!({"schema_version": 1, "blocks": [
                {"kind": "list", "attrs": {"ordered": true}, "children": [
                    {"kind": "paragraph", "attrs": {"text": "First"}}]},
                {"kind": "group", "attrs": {"role": "faq"}, "children": [details("Why?", "So.")]}
            ]}),
            serde_json::json!({"schema_type": "howto"}),
        );
        let doc = structured_data(&post, "u").expect("howto");
        assert_eq!(doc["@type"], "HowTo");
        assert_eq!(doc["step"][0]["text"], "First");
        assert_eq!(pairs(&post), [("Why?".to_owned(), "So.".to_owned())]);
    }

    #[test]
    fn a_faq_answer_keeps_words_nested_below_the_question() {
        let para = |text: &str| serde_json::json!({"kind": "paragraph", "attrs": {"text": text}});
        let post = post(
            serde_json::json!({"schema_version": 1, "blocks": [
                {"kind": "group", "attrs": {"role": "faq"}, "children": [
                    {"kind": "details", "attrs": {"summary": "Why?"}, "children": [
                        {"kind": "group", "attrs": {}, "children": [
                            {"kind": "list", "attrs": {}, "children": [para("First.")]}]},
                        para("Second.")]}]}
            ]}),
            serde_json::json!({}),
        );
        assert_eq!(
            pairs(&post),
            [("Why?".to_owned(), "First. Second.".to_owned())]
        );
    }

    #[test]
    fn a_how_to_step_in_a_timed_block_follows_its_window() {
        let step = |text: &str| serde_json::json!({"kind": "paragraph", "attrs": {"text": text}});
        let timed = |attrs: serde_json::Value, children: serde_json::Value| serde_json::json!({"kind": "timed", "attrs": attrs, "children": children});
        let open = || serde_json::json!({"from": "2000-01-01T00:00:00Z"});
        let list = serde_json::json!({"kind": "list", "attrs": {"ordered": true}, "children": [
            step("First"),
            timed(serde_json::json!({"until": "2000-01-01T00:00:00Z"}), serde_json::json!([step("Gone")])),
            timed(serde_json::json!({"from": "2999-01-01T00:00:00Z"}), serde_json::json!([step("Later")])),
            timed(open(), serde_json::json!([step("Now")])),
        ]});
        let post = post(
            serde_json::json!({"schema_version": 1, "blocks": [timed(open(), serde_json::json!([list]))]}),
            serde_json::json!({"schema_type": "howto"}),
        );
        let doc = structured_data(&post, "u").expect("howto");
        let steps: Vec<&str> = doc["step"]
            .as_array()
            .expect("steps")
            .iter()
            .filter_map(|s| s["text"].as_str())
            .collect();
        assert_eq!(steps, ["First", "Now"]);
    }

    #[test]
    fn a_question_outside_its_time_window_is_not_told() {
        let timed = |attrs: serde_json::Value, q: &str| {
            serde_json::json!({"kind": "timed", "attrs": attrs, "children": [
                {"kind": "group", "attrs": {"role": "faq"}, "children": [details(q, "So.")]}]})
        };
        let blocks = serde_json::json!([
            timed(
                serde_json::json!({"from": "2999-01-01T00:00:00Z"}),
                "Later?"
            ),
            timed(
                serde_json::json!({"until": "2000-01-01T00:00:00Z"}),
                "Gone?"
            ),
            timed(serde_json::json!({"from": "2000-01-01T00:00:00Z"}), "Now?"),
        ]);
        assert_eq!(asked(&blocks, serde_json::json!({})), ["Now?"]);
    }

    #[test]
    fn a_time_window_inside_a_faq_group_is_kept_too() {
        let timed = |attrs: serde_json::Value, q: &str| serde_json::json!({"kind": "timed", "attrs": attrs, "children": [details(q, "So.")]});
        let faq = serde_json::json!({"kind": "group", "attrs": {"role": "faq"}, "children": [
            details("Always?", "So."),
            timed(serde_json::json!({"until": "2000-01-01T00:00:00Z"}), "Gone?"),
            timed(serde_json::json!({"from": "2000-01-01T00:00:00Z"}), "Now?"),
        ]});
        let blocks = serde_json::json!([{"kind": "group", "attrs": {}, "children": [faq]}]);
        assert_eq!(asked(&blocks, serde_json::json!({})), ["Always?", "Now?"]);
    }

    #[test]
    fn strip_tags_keeps_words_only() {
        assert_eq!(strip_tags("a <b>b</b>&amp;c  <br> d"), "a b&c d");
        assert_eq!(strip_tags("latency < 5 ms"), "latency < 5 ms");
        assert_eq!(strip_tags("a < b and 1<2 and <"), "a < b and 1<2 and <");
    }
}
