//! The site audit's rules, over the content model rather than a crawl:
//! broken internal links, titles and descriptions, image alt text,
//! redirect chains and loops, orphan pages, canonicals and page size.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::Serialize;
use vyasa_common::AppError;
use vyasa_core::block::{Block, BlockKind};
use vyasa_db::content_models::{PostRow, PostStatus, PostType, Taxonomy};
use vyasa_db::repo::PostFilter;

use crate::state::AppState;

/// Content past this many bytes of stored blocks is reported as oversized.
pub const MAX_CONTENT_BYTES: usize = 200 * 1024;

/// How much a finding matters: errors can fail a deploy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// A visitor or crawler hits something that does not work.
    Error,
    /// Worth fixing.
    Warning,
}

/// The rule a finding came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    /// A link to an address on this site that nothing answers.
    BrokenLink,
    /// A canonical path that nothing answers.
    BrokenCanonical,
    /// Redirects that lead back to where they started.
    RedirectLoop,
    /// A redirect that lands on another redirect.
    RedirectChain,
    /// No title.
    MissingTitle,
    /// The same title on several entries.
    DuplicateTitle,
    /// No meta description and no excerpt.
    MissingDescription,
    /// The same description on several entries.
    DuplicateDescription,
    /// An image without alt text.
    MissingAlt,
    /// A page nothing links to.
    Orphan,
    /// Stored content past [`MAX_CONTENT_BYTES`].
    Oversized,
}

/// One thing the audit found.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Finding {
    /// Which rule.
    pub rule: Rule,
    /// How much it matters.
    pub severity: Severity,
    /// The address the finding is about.
    pub path: String,
    /// The addresses involved: referrers, the other duplicates, the chain.
    pub related: Vec<String>,
}

/// A published, publicly served entry as the audit sees it.
pub struct Page {
    /// Its public path.
    pub path: String,
    /// `seo_title`, else the title.
    pub title: String,
    /// `seo_description`, else the excerpt.
    pub description: Option<String>,
    /// `seo_canonical_path`, when set.
    pub canonical_path: Option<String>,
    /// Marked `noindex`: left out of the search-facing rules.
    pub noindex: bool,
    /// Whether it is reachable only through links (a page, not a listed post).
    pub needs_inbound: bool,
    /// Every `href` it carries.
    pub links: Vec<String>,
    /// Its block document.
    pub content: serde_json::Value,
}

/// What the audit reads.
pub struct Site<'a> {
    /// Published entries.
    pub pages: &'a [Page],
    /// `(from, to)` redirects.
    pub redirects: &'a [(String, String)],
    /// The site's absolute base URL, empty when unset.
    pub base_url: &'a str,
    /// Links held outside entries (menus).
    pub menu_links: &'a [String],
    /// Whether a path that is no entry is still served (home, archives, media).
    pub serves: &'a dyn Fn(&str) -> bool,
}

/// The path a link points at on this site, without query, fragment or
/// trailing slash; `None` for anything elsewhere.
#[must_use]
pub fn internal_path(href: &str, base_url: &str) -> Option<String> {
    let href = href.trim();
    let base = base_url.trim_end_matches('/');
    let local = match href.strip_prefix(base) {
        Some(rest)
            if !base.is_empty() && (rest.is_empty() || rest.starts_with(['/', '?', '#'])) =>
        {
            rest
        }
        _ if href.starts_with('/') && !href.starts_with("//") => href,
        _ => return None,
    };
    let path = local.split(['?', '#']).next().unwrap_or("");
    let path = path.trim_end_matches('/');
    Some(if path.is_empty() {
        "/".into()
    } else {
        path.into()
    })
}

fn images_without_alt(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|b| {
            let missing = b.kind == BlockKind::Image
                && b.attrs
                    .get("alt")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|a| a.trim().is_empty());
            usize::from(missing) + images_without_alt(&b.children)
        })
        .sum()
}

fn finding(rule: Rule, severity: Severity, path: &str, related: Vec<String>) -> Finding {
    Finding {
        rule,
        severity,
        path: path.to_owned(),
        related,
    }
}

fn owned(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|s| (*s).to_owned()).collect()
}

/// Loops are reported once; chains from every address that starts one and
/// ends somewhere.
fn redirect_findings(redirects: &HashMap<&str, &str>, out: &mut Vec<Finding>) {
    let mut froms: Vec<&str> = redirects.keys().copied().collect();
    froms.sort_unstable();
    let mut in_loop = BTreeSet::new();
    for from in froms {
        let mut chain = vec![from];
        let mut at = from;
        let mut loops = false;
        while let Some(&to) = redirects.get(at) {
            if let Some(start) = chain.iter().position(|p| *p == to) {
                loops = true;
                if start == 0 && !in_loop.contains(from) {
                    in_loop.extend(chain.iter().copied());
                    out.push(finding(
                        Rule::RedirectLoop,
                        Severity::Error,
                        from,
                        owned(&chain),
                    ));
                }
                break;
            }
            chain.push(to);
            at = to;
        }
        if !loops && chain.len() > 2 {
            out.push(finding(
                Rule::RedirectChain,
                Severity::Warning,
                from,
                owned(&chain),
            ));
        }
    }
}

fn duplicates<'a>(
    rule: Rule,
    values: impl Iterator<Item = (&'a str, &'a str)>,
    out: &mut Vec<Finding>,
) {
    let mut by_value: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for (value, path) in values {
        by_value
            .entry(value.trim().to_lowercase())
            .or_default()
            .push(path);
    }
    for paths in by_value.into_values().filter(|p| p.len() > 1) {
        out.push(finding(
            rule,
            Severity::Warning,
            paths[0],
            owned(&paths[1..]),
        ));
    }
}

/// The rules about one entry on its own, besides its links.
fn page_findings(page: &Page, out: &mut Vec<Finding>) {
    let mut warn = |rule| out.push(finding(rule, Severity::Warning, &page.path, vec![]));
    if !page.noindex
        && page
            .description
            .as_deref()
            .is_none_or(|d| d.trim().is_empty())
    {
        warn(Rule::MissingDescription);
    }
    if serde_json::from_value::<vyasa_core::BlockDocument>(page.content.clone())
        .is_ok_and(|doc| images_without_alt(&doc.blocks) > 0)
    {
        warn(Rule::MissingAlt);
    }
    if page.content.to_string().len() > MAX_CONTENT_BYTES {
        warn(Rule::Oversized);
    }
    if page.title.trim().is_empty() {
        out.push(finding(
            Rule::MissingTitle,
            Severity::Error,
            &page.path,
            vec![],
        ));
    }
}

/// Broken links and canonicals, and the pages nothing reaches.
fn link_findings(site: &Site<'_>, redirects: &HashMap<&str, &str>, out: &mut Vec<Finding>) {
    let known: BTreeSet<&str> = site.pages.iter().map(|p| p.path.as_str()).collect();
    let answers = |p: &str| known.contains(p) || redirects.contains_key(p) || (site.serves)(p);
    let mut broken: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    let mut linked: BTreeSet<String> = site
        .menu_links
        .iter()
        .filter_map(|h| internal_path(h, site.base_url))
        .collect();

    for page in site.pages {
        for target in page
            .links
            .iter()
            .filter_map(|h| internal_path(h, site.base_url))
        {
            if !answers(&target) {
                broken.entry(target.clone()).or_default().insert(&page.path);
            }
            if target != page.path {
                // A link through a redirect still reaches its destination.
                if let Some(to) = redirects.get(target.as_str()) {
                    linked.insert((*to).to_owned());
                }
                linked.insert(target);
            }
        }
        if let Some(c) = page
            .canonical_path
            .as_deref()
            .and_then(|c| internal_path(c, site.base_url))
            .filter(|c| !answers(c))
        {
            out.push(finding(
                Rule::BrokenCanonical,
                Severity::Error,
                &page.path,
                vec![c],
            ));
        }
    }
    for (from, to) in site.redirects {
        if let Some(to) = internal_path(to, site.base_url).filter(|to| !answers(to)) {
            broken.entry(to).or_default().insert(from);
        }
    }
    for (target, referrers) in broken {
        let related = referrers.into_iter().map(str::to_owned).collect();
        out.push(finding(Rule::BrokenLink, Severity::Error, &target, related));
    }
    for page in site.pages {
        if page.needs_inbound && !linked.contains(&page.path) {
            out.push(finding(Rule::Orphan, Severity::Warning, &page.path, vec![]));
        }
    }
}

/// Every finding, errors first, then by rule and path.
#[must_use]
pub fn audit(site: &Site<'_>) -> Vec<Finding> {
    let redirects: HashMap<&str, &str> = site
        .redirects
        .iter()
        .map(|(f, t)| (f.as_str(), t.as_str()))
        .collect();
    let mut out = Vec::new();
    link_findings(site, &redirects, &mut out);
    redirect_findings(&redirects, &mut out);
    for page in site.pages {
        page_findings(page, &mut out);
    }
    // Entries that ask not to be indexed, or point elsewhere, may repeat.
    let indexed = || {
        site.pages
            .iter()
            .filter(|p| !p.noindex && p.canonical_path.as_deref().is_none_or(|c| c == p.path))
    };
    duplicates(
        Rule::DuplicateTitle,
        indexed()
            .filter(|p| !p.title.trim().is_empty())
            .map(|p| (p.title.as_str(), p.path.as_str())),
        &mut out,
    );
    duplicates(
        Rule::DuplicateDescription,
        indexed().filter_map(|p| {
            let d = p.description.as_deref().filter(|d| !d.trim().is_empty())?;
            Some((d, p.path.as_str()))
        }),
        &mut out,
    );
    out.sort_by(|a, b| (a.severity, a.rule, &a.path).cmp(&(b.severity, b.rule, &b.path)));
    out
}

/// What a run of the audit answers.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Report {
    /// Entries audited.
    pub pages: usize,
    /// Findings of [`Severity::Error`].
    pub errors: usize,
    /// Findings of [`Severity::Warning`].
    pub warnings: usize,
    /// Errors first, then by rule and path.
    pub findings: Vec<Finding>,
}

/// Rows read per query while loading the site.
const PAGE_SIZE: u32 = 500;

/// Addresses the public router answers whatever the content.
fn is_fixed_address(path: &str) -> bool {
    const EXACT: &[&str] = &[
        "/",
        "/search",
        "/feed.xml",
        "/atom.xml",
        "/sitemap.xml",
        "/robots.txt",
        "/llms.txt",
        "/llms-full.txt",
        "/indexnow.txt",
        "/favicon.ico",
        "/logo",
        "/custom.css",
        "/login",
        "/admin",
    ];
    const PREFIXES: &[&str] = &[
        "/admin/",
        "/api/",
        "/archive/",
        "/assets/",
        "/brand/",
        "/plugin-assets/",
        "/theme-assets/",
        "/registry/",
        "/_card/",
    ];
    EXACT.contains(&path) || PREFIXES.iter().any(|p| path.starts_with(p))
}

/// The links of a section tree: values under keys that name a link, and
/// `href`s inside any text.
fn layout_links(value: &serde_json::Value, key: &str, out: &mut Vec<String>) {
    match value {
        serde_json::Value::String(s) => {
            if ["href", "url", "link"].iter().any(|k| key.ends_with(k)) {
                out.push(s.clone());
            }
            for rest in s.split("href=\"").skip(1) {
                if let Some((href, _)) = rest.split_once('"') {
                    out.push(href.replace("&amp;", "&"));
                }
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                layout_links(v, key, out);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map {
                layout_links(v, k, out);
            }
        }
        _ => {}
    }
}

fn page_of(post: &PostRow, path: String, base: &str) -> Page {
    let meta = |key: &str| {
        post.meta
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let canonical_path = crate::public::page_meta::canonical_is_elsewhere(&post.meta, base, &path)
        .then(|| meta("seo_canonical").or_else(|| meta("seo_canonical_path")))
        .flatten();
    let mut links = crate::seo::hrefs_of(post);
    if let Some(layout) = &post.layout {
        layout_links(layout, "", &mut links);
    }
    Page {
        title: meta("seo_title").unwrap_or_else(|| post.title.clone()),
        description: meta("seo_description").or_else(|| post.excerpt.clone()),
        canonical_path,
        noindex: crate::search_indexer::asks_noindex(&post.meta),
        needs_inbound: post.post_type == PostType::Page,
        links,
        content: post.content.clone(),
        path,
    }
}

/// Every published entry of a publicly served type.
async fn published(state: &AppState) -> Result<Vec<PostRow>, AppError> {
    let public = crate::policy::PublicTypes::load(&state.plugin_surface, &state.pool).await;
    let mut out = Vec::new();
    let mut offset = 0;
    loop {
        let filter = PostFilter {
            status: Some(PostStatus::Published),
            limit: PAGE_SIZE,
            offset,
            ..PostFilter::default()
        };
        let rows = state.posts.list(&filter).await?;
        let last = rows.len() < PAGE_SIZE as usize;
        out.extend(rows.into_iter().filter(|p| public.opens(p.post_type)));
        if last {
            return Ok(out);
        }
        offset += PAGE_SIZE;
    }
}

async fn all_redirects(pool: &sqlx::PgPool) -> Result<Vec<(String, String)>, AppError> {
    let mut out = Vec::new();
    loop {
        let offset = i64::try_from(out.len()).unwrap_or(i64::MAX);
        let (rows, total) =
            crate::seo::list_redirects(pool, crate::seo::REDIRECTS_PAGE_MAX, offset).await?;
        let done = rows.is_empty();
        out.extend(rows.into_iter().map(|r| (r.from_path, r.to_path)));
        if done || i64::try_from(out.len()).unwrap_or(i64::MAX) >= total {
            return Ok(out);
        }
    }
}

/// Archive addresses that exist: categories and tags (with their feeds)
/// and the archives of public custom types.
async fn archives(state: &AppState) -> Result<HashSet<String>, AppError> {
    let mut out = HashSet::new();
    let terms = vyasa_db::repo::TermsRepo::new(state.pool.clone());
    for (taxonomy, base) in [(Taxonomy::Category, "category"), (Taxonomy::Tag, "tag")] {
        for t in terms.list(Some(taxonomy), false).await? {
            out.insert(format!("/{base}/{}", t.term.slug));
            out.insert(format!("/{base}/{}/feed.xml", t.term.slug));
        }
    }
    for decl in crate::entry_fields::served_types(&state.plugin_surface, &state.pool).await {
        if decl.public && decl.has_archive {
            out.insert(format!("/{}", decl.slug));
        }
    }
    Ok(out)
}

/// The author pages among `targets` that exist.
async fn authors(state: &AppState, targets: &[String]) -> Result<HashSet<String>, AppError> {
    let users = vyasa_db::repo::UsersRepo::new(state.pool.clone());
    let wanted: BTreeSet<&str> = targets
        .iter()
        .map(String::as_str)
        .filter(|t| t.starts_with("/author/"))
        .collect();
    let mut out = HashSet::new();
    for path in wanted {
        let name = path.trim_start_matches("/author/");
        if users.public_author_by_username(name).await?.is_some() {
            out.insert(path.to_owned());
        }
    }
    Ok(out)
}

/// Loads the site and audits it.
///
/// # Errors
/// [`AppError::Db`] on failure.
pub async fn run(state: &AppState) -> Result<Report, AppError> {
    let base = state.options_service.site_url().await.unwrap_or_default();
    let base = base.trim_end_matches('/');
    let pattern = crate::permalinks::pattern(state).await;
    let mut pages = Vec::new();
    // Password-protected entries answer links but have nothing to audit.
    let mut extra = archives(state).await?;
    for post in published(state).await? {
        let path = pattern.path_for(&post);
        if post.password_hash.is_some() {
            extra.insert(path);
        } else {
            pages.push(page_of(&post, path, base));
        }
    }
    let redirects = all_redirects(&state.pool).await?;
    let mut menu_links = Vec::new();
    for menu in state.menus.list().await? {
        menu_links.extend(state.menus.items(menu.id).await?.into_iter().map(|i| i.url));
    }
    let targets: Vec<String> = pages
        .iter()
        .flat_map(|p| p.links.iter())
        .chain(&menu_links)
        .chain(redirects.iter().map(|r| &r.1))
        .filter_map(|h| internal_path(h, base))
        .collect();
    extra.extend(authors(state, &targets).await?);
    let known: HashSet<&str> = pages.iter().map(|p| p.path.as_str()).collect();
    let serves = |p: &str| {
        is_fixed_address(p)
            || extra.contains(p)
            // The markdown mirror of an entry.
            || p.strip_suffix(".md").is_some_and(|p| known.contains(p))
    };
    let findings = audit(&Site {
        pages: &pages,
        redirects: &redirects,
        base_url: base,
        menu_links: &menu_links,
        serves: &serves,
    });
    let errors = findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    Ok(Report {
        pages: pages.len(),
        errors,
        warnings: findings.len() - errors,
        findings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(path: &str, links: &[&str]) -> Page {
        Page {
            path: path.into(),
            title: format!("Title {path}"),
            description: Some(format!("About {path}")),
            canonical_path: None,
            noindex: false,
            needs_inbound: false,
            links: owned(links),
            content: serde_json::json!({"schema_version": 1, "blocks": []}),
        }
    }

    fn run(pages: &[Page], redirects: &[(&str, &str)]) -> Vec<Finding> {
        let redirects: Vec<(String, String)> = redirects
            .iter()
            .map(|(f, t)| ((*f).into(), (*t).into()))
            .collect();
        audit(&Site {
            pages,
            redirects: &redirects,
            base_url: "https://example.com/",
            menu_links: &["/menu".into()],
            serves: &|p| p == "/",
        })
    }

    fn of(found: &[Finding], rule: Rule) -> Vec<(&str, Vec<&str>)> {
        found
            .iter()
            .filter(|f| f.rule == rule)
            .map(|f| {
                let related = f.related.iter().map(String::as_str).collect();
                (f.path.as_str(), related)
            })
            .collect()
    }

    #[test]
    fn internal_paths_are_only_this_sites() {
        let base = "https://example.com";
        assert_eq!(internal_path("/a/?q=1#x", base), Some("/a".into()));
        assert_eq!(internal_path("https://example.com", base), Some("/".into()));
        assert_eq!(internal_path("https://example.com.evil/a", base), None);
        assert_eq!(internal_path("//other/a", base), None);
        assert_eq!(internal_path("mailto:a@b.c", ""), None);
    }

    #[test]
    fn broken_links_name_their_referrers() {
        let pages = [
            page("/a", &["/gone", "/b", "/", "/old", "https://other.test/x"]),
            page("/b", &["https://example.com/gone/"]),
        ];
        let found = run(&pages, &[("/old", "/b")]);
        assert_eq!(of(&found, Rule::BrokenLink), [("/gone", vec!["/a", "/b"])]);
        assert_eq!(found[0].severity, Severity::Error);
    }

    #[test]
    fn a_redirect_to_nowhere_is_a_broken_link() {
        let found = run(&[], &[("/old", "/gone")]);
        assert_eq!(of(&found, Rule::BrokenLink), [("/gone", vec!["/old"])]);
    }

    #[test]
    fn layout_links_are_the_link_keys_and_inline_hrefs() {
        let mut out = Vec::new();
        layout_links(
            &serde_json::json!({"sections": [
                {"settings": {"button_url": "/a", "href": "/b", "title": "/not-a-link"}},
                {"blocks": [{"text": "<a href=\"/c?x=1&amp;y=2\">c</a>"}]}
            ]}),
            "",
            &mut out,
        );
        out.sort();
        assert_eq!(out, ["/a", "/b", "/c?x=1&y=2"]);
    }

    #[test]
    fn fixed_addresses_are_served() {
        for p in ["/", "/search", "/archive/2026/01", "/api/v1/media/3/raw"] {
            assert!(is_fixed_address(p), "{p}");
        }
        for p in ["/about", "/category/x", "/searching"] {
            assert!(!is_fixed_address(p), "{p}");
        }
    }

    #[test]
    fn orphans_are_pages_nothing_reaches() {
        let mut pages = [
            page("/a", &["/old", "/a"]),
            page("/b", &[]),
            page("/menu", &[]),
        ];
        for p in &mut pages {
            p.needs_inbound = true;
        }
        let found = run(&pages, &[("/old", "/b")]);
        assert_eq!(of(&found, Rule::Orphan), [("/a", vec![])]);
    }

    #[test]
    fn redirect_loops_and_chains() {
        let found = run(
            &[],
            &[
                ("/a", "/b"),
                ("/b", "/a"),
                ("/in", "/a"),
                ("/x", "/y"),
                ("/y", "/z"),
            ],
        );
        assert_eq!(of(&found, Rule::RedirectLoop), [("/a", vec!["/a", "/b"])]);
        assert_eq!(
            of(&found, Rule::RedirectChain),
            [("/x", vec!["/x", "/y", "/z"])]
        );
    }

    #[test]
    fn titles_descriptions_alt_canonical_and_size() {
        let a = {
            let mut a = page("/a", &[]);
            a.content = serde_json::json!({"schema_version": 1, "blocks": [
                {"kind": "image", "attrs": {"mediaId": 1, "alt": " "}}
            ]});
            a
        };
        let mut b = page("/b", &[]);
        b.title = a.title.to_uppercase();
        b.description.clone_from(&a.description);
        let mut c = page("/c", &[]);
        c.title = String::new();
        c.description = None;
        c.canonical_path = Some("/nowhere".into());
        c.content = serde_json::json!({"pad": "x".repeat(MAX_CONTENT_BYTES)});
        let found = run(&[a, b, c], &[]);
        assert_eq!(of(&found, Rule::DuplicateTitle), [("/a", vec!["/b"])]);
        assert_eq!(of(&found, Rule::DuplicateDescription), [("/a", vec!["/b"])]);
        assert_eq!(of(&found, Rule::MissingAlt), [("/a", vec![])]);
        assert_eq!(of(&found, Rule::MissingTitle), [("/c", vec![])]);
        assert_eq!(of(&found, Rule::MissingDescription), [("/c", vec![])]);
        assert_eq!(
            of(&found, Rule::BrokenCanonical),
            [("/c", vec!["/nowhere"])]
        );
        assert_eq!(of(&found, Rule::Oversized), [("/c", vec![])]);
    }
}
