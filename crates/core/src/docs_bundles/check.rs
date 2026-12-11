//! The check of a verified docs bundle (docs bundles stage 2b; design section 5, step 3), the parts that need no
//! search index.
//!
//! [`crawl`] reads the bundle the way its preview serves it, from the node's cache: every page the manifest lists must
//! open (its body and metadata read and parse), every declared scope must have its sidebar, and every link into the
//! bundle's own version (`href` and `src` of the elements in the page and sidebar HTML, and the pager and breadcrumb
//! URLs of the page metadata) must resolve to a page, a redirect to a page, an asset of the bundle or the version's
//! search. Links to other versions, other products or other sites are not this bundle's to answer for and are skipped;
//! fragments are not checked. [`size_within`] is the gate against the bundle a channel serves now: page count and
//! total size within 10% unless forced.

use std::fmt::Write as _;

use vyasa_common::AppError;

use super::cache::{Cache, Index, Page};
use super::html::attributes;
use super::unpack::safe_segments;

/// The most problems a check reports (the count is always whole).
pub const MAX_PROBLEMS: usize = 20;

/// What [`crawl`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Crawl {
    /// Pages opened.
    pub pages: usize,
    /// Links into the bundle's version that were resolved.
    pub links: usize,
    /// The first [`MAX_PROBLEMS`] problems, in the order found.
    pub problems: Vec<String>,
    /// All problems found.
    pub problem_count: usize,
}

impl Crawl {
    /// Records a problem.
    pub fn problem(&mut self, message: String) {
        self.problem_count += 1;
        if self.problems.len() < MAX_PROBLEMS {
            self.problems.push(message);
        }
    }
}

/// Crawls the unpacked bundle `bundle_id` of `cache`.
///
/// # Errors
/// Not found when the bundle is not unpacked; internal when its index cannot be read. A page that does not open is a
/// problem, not an error.
pub fn crawl(cache: &Cache, bundle_id: &str) -> Result<Crawl, AppError> {
    let index = cache.index(bundle_id)?;
    let prefix = format!(
        "/docs/{}/{}",
        index.manifest.product, index.manifest.version_slug
    );
    let mut out = Crawl::default();
    let mut paths: Vec<&str> = index.pages().collect();
    paths.sort_unstable();
    for path in paths {
        // One read per file: a disk fault keeps its own error and propagates (the check is retried, not recorded as
        // failed); what is wrong with the bytes read is the bundle's content, a problem.
        let page = match read_page(cache, bundle_id, path)? {
            Ok(page) => page,
            Err(reason) => {
                out.problem(format!("page /{path} does not open: {reason}"));
                continue;
            }
        };
        out.pages += 1;
        let at = format!("page /{path}");
        for link in attribute_links(&page.html) {
            check_link(&index, &prefix, &at, &link, &mut out);
        }
        for url in meta_links(&page.meta) {
            check_link(&index, &prefix, &at, url, &mut out);
        }
    }
    for scope in index.scopes() {
        let at = format!("sidebar {}", scope.path);
        check_link(&index, &prefix, &at, &scope.url, &mut out);
        if scope.path.contains('/') || safe_segments(&scope.path).is_none() {
            continue;
        }
        let file = cache
            .dir()
            .join(bundle_id)
            .join("nav")
            .join(format!("{}.html", scope.path));
        // `Cache::sidebar` serves this file for every page under the scope: a missing one is the bundle's content, a
        // disk fault propagates (the check is retried, not recorded as failed).
        let bytes = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                out.problem(format!("{at}: nav/{}.html is missing", scope.path));
                continue;
            }
            Err(e) => {
                return Err(AppError::internal_msg(format!(
                    "docs check: {}: {e}",
                    file.display()
                )));
            }
        };
        match String::from_utf8(bytes) {
            Ok(html) => {
                for link in attribute_links(&html) {
                    check_link(&index, &prefix, &at, &link, &mut out);
                }
            }
            Err(e) => out.problem(format!("{at} does not open: it is not UTF-8: {e}")),
        }
    }
    Ok(out)
}

/// Whether a bundle of `pages` pages and `bytes` bytes is within 10% of the active one's on both counts. An active
/// bundle with no pages (or no bytes) compares on the other count only.
#[must_use]
pub fn size_within(pages: i64, bytes: i64, active_pages: i64, active_bytes: i64) -> bool {
    let near = |new: i64, old: i64| {
        old <= 0 || i128::from(new).abs_diff(i128::from(old)) * 10 <= i128::from(old).unsigned_abs()
    };
    near(pages, active_pages) && near(bytes, active_bytes)
}

/// Resolves `link` when it points into the bundle's version (`prefix`), recording a problem when it does not resolve.
fn check_link(index: &Index, prefix: &str, at: &str, link: &str, out: &mut Crawl) {
    let Some(rest) = link.strip_prefix(prefix) else {
        return;
    };
    if !(rest.is_empty() || rest.starts_with(['/', '#', '?'])) {
        return;
    }
    out.links += 1;
    let path = rest.split(['#', '?']).next().unwrap_or_default();
    let path = path.trim_start_matches('/').trim_end_matches('/');
    let Some(path) = percent_decode(path) else {
        out.problem(format!("{at}: link {link} is not a valid address"));
        return;
    };
    let resolves = if path == "_search" {
        true
    } else if let Some(name) = path.strip_prefix("_assets/") {
        index.has_asset(name)
    } else {
        index.has_page(&path) || index.redirect(&path).is_some_and(|to| index.has_page(to))
    };
    if !resolves {
        out.problem(format!("{at}: link {link} does not resolve"));
    }
}

/// The values of the `href` and `src` attributes of the elements of `html` (never text or code that holds such an
/// attribute), entity-decoded for the `&amp;` the sanitizer writes.
fn attribute_links(html: &str) -> Vec<String> {
    attributes(html)
        .into_iter()
        .filter(|a| a.name.eq_ignore_ascii_case("href") || a.name.eq_ignore_ascii_case("src"))
        .map(|a| a.value.replace("&amp;", "&"))
        .collect()
}

/// The link targets of a page's metadata, the fields the chrome renders as links: the pager's `prev.url` and
/// `next.url` and each breadcrumb's `url`. Titles, excerpts and block text are not links, whatever they hold.
fn meta_links(meta: &serde_json::Value) -> Vec<&str> {
    let pager = ["prev", "next"].map(|rel| &meta["pager"][rel]["url"]);
    let crumbs = meta["breadcrumbs"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| &c["url"]);
    pager
        .into_iter()
        .chain(crumbs)
        .filter_map(serde_json::Value::as_str)
        .collect()
}

/// `s` with its `%XX` escapes decoded, as the router decodes a path; `None` for a bad escape or bytes that are not
/// UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    if !s.contains('%') {
        return Some(s.to_owned());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// A short summary of a crawl's problems, for the log.
#[must_use]
pub fn summary(crawl: &Crawl) -> String {
    let mut s = crawl.problems.join("; ");
    if crawl.problem_count > crawl.problems.len() {
        let _ = write!(
            s,
            "; and {} more",
            crawl.problem_count - crawl.problems.len()
        );
    }
    s
}

/// Reads the page's `.html` and `.json` once and builds the page from those bytes (the crawl does not read them again
/// through [`Cache::lookup`], so no second read can turn a disk fault into a problem). The outer error is an I/O
/// error other than a missing file, the original one with its path; the inner one is what is wrong with the content:
/// an unsafe path, a missing file, a body that is not UTF-8 or metadata that is not JSON.
fn read_page(cache: &Cache, bundle_id: &str, path: &str) -> Result<Result<Page, String>, AppError> {
    let stem = if path.is_empty() {
        "_root"
    } else if safe_segments(path).is_some() {
        path
    } else {
        return Ok(Err("its path is not a safe file name".to_owned()));
    };
    let pages = cache.dir().join(bundle_id).join("pages");
    let mut bytes = [Vec::new(), Vec::new()];
    for (ext, out) in ["html", "json"].into_iter().zip(&mut bytes) {
        let file = pages.join(format!("{stem}.{ext}"));
        match std::fs::read(&file) {
            Ok(b) => *out = b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Err(format!("pages/{stem}.{ext} is missing")));
            }
            Err(e) => {
                return Err(AppError::internal_msg(format!(
                    "docs check: {}: {e}",
                    file.display()
                )));
            }
        }
    }
    let [html, meta] = bytes;
    Ok(Page::from_bytes(html, &meta))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_bundles::test_bundle::bundle;
    use crate::docs_bundles::unpack::unpack;

    fn cache_with(files: &[(&str, &str)]) -> (tempfile::TempDir, Cache, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (id, bytes) = bundle("0-3", files);
        unpack(bytes.as_slice(), dir.path(), Some(&id)).expect("unpacks");
        let cache = Cache::new(dir.path());
        (dir, cache, id)
    }

    const ASSET: &str = "0000000000000000000000000000000000000000000000000000000000000000.png";

    fn good() -> Vec<(String, String)> {
        vec![
            (
                "pages/_root.html".into(),
                format!(
                    r#"<p><a href="/docs/engine/0-3/guides/">g</a> <a href="/docs/engine/0-3/old">o</a>
<img src="/docs/engine/0-3/_assets/{ASSET}"> <a href="/docs/engine/0-3?q=a&amp;b=c#top">self</a>
<a href="/docs/engine/0-2/gone">older</a> <a href="https://example.com/x">out</a>
<a href="/docs/engine/0-3/_search?q=x">s</a> <a href="/docs/engine/0-3/a%20b">sp</a></p>"#
                ),
            ),
            (
                "pages/_root.json".into(),
                r#"{"title":"Root","pager":{"next":{"url":"/docs/engine/0-3/guides"}}}"#.into(),
            ),
            ("pages/guides.html".into(), "<p>g</p>".into()),
            (
                "pages/guides.json".into(),
                r#"{"title":"Guides","breadcrumbs":[{"url":"/docs/engine/0-3"}]}"#.into(),
            ),
            ("pages/a b.html".into(), "<p>space</p>".into()),
            ("pages/a b.json".into(), r#"{"title":"Space"}"#.into()),
            (format!("assets/{ASSET}"), "png".into()),
            ("redirects.json".into(), r#"{"old":"guides"}"#.into()),
            (
                "nav/guides.html".into(),
                r#"<nav><a href="/docs/engine/0-3/guides" data-p="guides">G</a></nav>"#.into(),
            ),
            (
                "nav/index.json".into(),
                r#"{"scopes":[{"scope":"guides","title":"G","url":"/docs/engine/0-3/guides"}]}"#
                    .into(),
            ),
        ]
    }

    fn refs(files: &[(String, String)]) -> Vec<(&str, &str)> {
        files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect()
    }

    #[test]
    fn a_whole_bundle_passes_and_skips_links_it_does_not_answer_for() {
        let files = good();
        let (_d, cache, id) = cache_with(&refs(&files));
        let crawl = crawl(&cache, &id).expect("crawl");
        assert_eq!(crawl.problems, Vec::<String>::new());
        assert_eq!(crawl.pages, 3);
        // root: guides/, old, asset, self, _search, a%20b; pager; guides: breadcrumb; scope url; nav link.
        assert_eq!(crawl.links, 10);
    }

    #[test]
    fn broken_links_are_named_where_they_are() {
        let mut files = good();
        files[2].1 = r#"<p><a href="/docs/engine/0-3/nope">x</a><img src="/docs/engine/0-3/_assets/zz.png"></p>"#.into();
        files[1].1 =
            r#"{"title":"Root","pager":{"next":{"url":"/docs/engine/0-3/missing"}}}"#.into();
        files[0]
            .1
            .push_str(r#"<a href="/docs/engine/0-3/bad%zz">b</a>"#);
        let (_d, cache, id) = cache_with(&refs(&files));
        let crawl = crawl(&cache, &id).expect("crawl");
        assert_eq!(
            crawl.problems,
            vec![
                "page /: link /docs/engine/0-3/bad%zz is not a valid address",
                "page /: link /docs/engine/0-3/missing does not resolve",
                "page /guides: link /docs/engine/0-3/nope does not resolve",
                "page /guides: link /docs/engine/0-3/_assets/zz.png does not resolve",
            ]
        );
        assert_eq!(crawl.problem_count, 4);
    }

    #[test]
    fn a_redirect_to_a_missing_page_is_a_problem() {
        let mut files = good();
        files[7].1 = r#"{"old":"gone"}"#.into();
        let (_d, cache, id) = cache_with(&refs(&files));
        let crawl = crawl(&cache, &id).expect("crawl");
        assert_eq!(
            crawl.problems,
            vec!["page /: link /docs/engine/0-3/old does not resolve"]
        );
    }

    #[test]
    fn a_page_that_does_not_open_is_a_problem() {
        let files = good();
        let (d, cache, id) = cache_with(&refs(&files));
        std::fs::remove_file(d.path().join(&id).join("pages/guides.json")).expect("rm");
        let crawl = crawl(&cache, &id).expect("crawl");
        assert_eq!(crawl.pages, 2);
        assert_eq!(crawl.problem_count, 1);
        assert!(
            crawl.problems[0].starts_with("page /guides does not open"),
            "{:?}",
            crawl.problems
        );
    }

    #[test]
    fn bytes_that_do_not_parse_are_a_problem_not_an_error() {
        let files = good();
        let (d, cache, id) = cache_with(&refs(&files));
        let pages = d.path().join(&id).join("pages");
        std::fs::write(pages.join("guides.json"), b"{not json").expect("write");
        std::fs::write(pages.join("a b.html"), [0xff_u8, 0xfe]).expect("write");
        let crawl = crawl(&cache, &id).expect("content faults are problems");
        assert_eq!(crawl.problem_count, 2, "{:?}", crawl.problems);
        assert!(
            crawl
                .problems
                .iter()
                .any(|p| p.starts_with("page /guides does not open: the metadata is not JSON")),
            "{:?}",
            crawl.problems
        );
        assert!(
            crawl
                .problems
                .iter()
                .any(|p| p.starts_with("page /a b does not open: the body is not UTF-8")),
            "{:?}",
            crawl.problems
        );
    }

    #[test]
    fn a_declared_scope_without_its_sidebar_is_a_problem() {
        let files = good();
        let (d, cache, id) = cache_with(&refs(&files));
        std::fs::remove_file(d.path().join(&id).join("nav/guides.html")).expect("rm");
        let crawl = crawl(&cache, &id).expect("crawl");
        assert_eq!(
            crawl.problems,
            vec!["sidebar guides: nav/guides.html is missing".to_owned()]
        );
    }

    #[test]
    fn a_sidebar_the_disk_cannot_read_propagates_its_error() {
        let files = good();
        let (d, cache, id) = cache_with(&refs(&files));
        let nav = d.path().join(&id).join("nav/guides.html");
        std::fs::remove_file(&nav).expect("rm");
        std::fs::create_dir(&nav).expect("mkdir");
        let err = crawl(&cache, &id).expect_err("a read fault propagates");
        assert!(err.to_string().contains("guides.html"), "{err}");
    }

    #[test]
    fn code_examples_and_titles_are_not_links() {
        let mut files = good();
        for (path, text) in &mut files {
            if path == "pages/guides.html" {
                *text = concat!(
                    r#"<pre><code>&lt;img src="/docs/engine/0-3/_assets/example.png"&gt;</code></pre>"#,
                    r#"<p>Use "/docs/engine/0-3/nope".</p>"#
                )
                .into();
            }
            if path == "pages/guides.json" {
                *text = r#"{"title":"/docs/engine/0-3/nope","excerpt":"/docs/engine/0-3/nope2","breadcrumbs":[{"url":"/docs/engine/0-3"}]}"#.into();
            }
        }
        let (_d, cache, id) = cache_with(&refs(&files));
        let crawl = crawl(&cache, &id).expect("crawl");
        assert!(crawl.problems.is_empty(), "{:?}", crawl.problems);
    }

    #[test]
    fn problems_are_capped_but_counted() {
        let mut c = Crawl::default();
        for i in 0..MAX_PROBLEMS + 3 {
            c.problem(format!("p{i}"));
        }
        assert_eq!(c.problems.len(), MAX_PROBLEMS);
        assert_eq!(c.problem_count, MAX_PROBLEMS + 3);
        assert!(summary(&c).ends_with("; and 3 more"), "{}", summary(&c));
    }

    #[test]
    fn size_is_within_ten_percent_on_both_counts() {
        assert!(size_within(110, 900, 100, 1000));
        assert!(!size_within(111, 1000, 100, 1000));
        assert!(!size_within(100, 1101, 100, 1000));
        assert!(!size_within(89, 1000, 100, 1000));
        assert!(size_within(5, 1000, 0, 1000), "no active pages: bytes only");
    }

    #[test]
    fn percent_escapes_decode_as_the_router_does() {
        assert_eq!(percent_decode("a%20b").as_deref(), Some("a b"));
        assert_eq!(percent_decode("plain").as_deref(), Some("plain"));
        assert_eq!(percent_decode("%e2%82%ac").as_deref(), Some("€"));
        assert_eq!(percent_decode("%zz"), None);
        assert_eq!(percent_decode("%2"), None);
        assert_eq!(percent_decode("%ff"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_page_is_a_disk_fault_not_a_failed_check() {
        use std::os::unix::fs::PermissionsExt as _;
        let files = good();
        let (dir, cache, id) = cache_with(&refs(&files));
        let meta = dir.path().join(&id).join("pages").join("guides.json");
        std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::File::open(&meta).is_ok() {
            // Running as root: permissions do not apply, nothing to check.
            return;
        }
        assert!(
            crawl(&cache, &id).is_err(),
            "a page the disk refuses propagates, so the check is retried"
        );
        std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let crawl = crawl(&cache, &id).expect("readable again");
        assert!(crawl.problems.is_empty(), "{:?}", crawl.problems);
    }

    #[test]
    fn a_page_that_opens_but_cannot_be_read_propagates_its_error() {
        let files = good();
        let (dir, cache, id) = cache_with(&refs(&files));
        // A folder in a page file's place: it opens, and the read fails (EISDIR), the read-time fault of a disk.
        let meta = dir.path().join(&id).join("pages").join("guides.json");
        std::fs::remove_file(&meta).expect("rm");
        std::fs::create_dir(&meta).expect("mkdir");
        let err = crawl(&cache, &id).expect_err("a read fault propagates");
        assert!(err.to_string().contains("guides.json"), "{err}");
    }
}
