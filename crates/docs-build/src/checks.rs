//! Checks that fail the build, so a broken bundle never leaves CI (design note §2 "Checks that fail the build", §8
//! limits): page paths are unique, none starts with `_` (reserved for Vyasa's own routes) and none is `index` (its
//! sidebar scope file would be `nav/index.json`, the scope list), every link into this
//! version resolves to one of its pages, a link to another product's docs names an allowed product, and the bundle
//! stays inside its size limits, and every page and sidebar's HTML is a fixed point of the site's HTML policy.

use std::collections::BTreeSet;

/// Most bytes a version may hold, unpacked.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Most files a version may hold.
pub const MAX_FILES: usize = 200_000;
/// Most links one sidebar may hold.
pub const MAX_NAV_LINKS: usize = 1_500;

/// Paths: each once, none starting with `_`, none `index`.
///
/// # Errors
/// Every duplicate and reserved path, one per line.
pub fn paths<'a>(paths: impl IntoIterator<Item = &'a str>) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    let mut bad = Vec::new();
    for p in paths {
        if p.starts_with('_') {
            bad.push(format!("{p}: a page path starting with `_` is reserved"));
        }
        if p == "index" {
            bad.push(format!(
                "{p}: the page path `index` is reserved (nav/index.json lists the sidebar scopes)"
            ));
        }
        if !seen.insert(p) {
            bad.push(format!("{p}: two pages have this path"));
        }
    }
    done(bad)
}

/// `html` (the file at `path` in the bundle) is a fixed point of the site's docs HTML policy
/// ([`vyasa_themes::sanitize_docs_html`]), the one Vyasa's verify job reads every `pages`/`nav` HTML file back through:
/// a file the policy would change is refused there. The builder writes its HTML through that policy, so this fails
/// only if the policy is not idempotent on it.
///
/// # Errors
/// The path and where the policy first changes the text.
pub fn sanitized(path: &str, html: &str) -> Result<(), String> {
    let clean = vyasa_themes::sanitize_docs_html(html);
    if clean == html {
        return Ok(());
    }
    let at = html
        .char_indices()
        .zip(clean.chars())
        .find(|((_, a), b)| a != b)
        .map_or_else(|| html.len().min(clean.len()), |((i, _), _)| i);
    let from = html.floor_char_boundary(at.saturating_sub(30));
    let quote = |s: &str| -> String { s.get(from..).unwrap_or("").chars().take(60).collect() };
    Err(format!(
        "{path}: not a fixed point of the site's HTML policy: at byte {at} it reads {:?}, the policy makes it {:?}",
        quote(html),
        quote(&clean)
    ))
}

fn done(mut bad: Vec<String>) -> Result<(), String> {
    if bad.is_empty() {
        return Ok(());
    }
    bad.sort();
    bad.dedup();
    Err(bad.join("\n"))
}

/// The `href` values of an HTML text, as written (entities other than `&amp;` are left alone).
fn hrefs(html: &str) -> Vec<String> {
    html.split("href=\"")
        .skip(1)
        .filter_map(|rest| rest.split_once('"').map(|(v, _)| v.replace("&amp;", "&")))
        .collect()
}

/// What a page's links must resolve to.
pub struct Links<'a> {
    /// This version's URL (`/docs/engine/0-3`).
    pub base: &'a str,
    /// This version's page paths (the root is the empty path).
    pub pages: &'a BTreeSet<String>,
    /// Products another product's docs may link to (`engine`, `platform`, ...).
    pub products: &'a BTreeSet<String>,
}

impl Links<'_> {
    /// Every `/docs/...` link of `html`, on page `page`, checked.
    ///
    /// # Errors
    /// Each broken link, one per line.
    pub fn check(&self, page: &str, html: &str) -> Result<(), String> {
        let mut bad = Vec::new();
        for href in hrefs(html) {
            let target = href.split(['#', '?']).next().unwrap_or("");
            let here = target
                .strip_prefix(self.base)
                .filter(|rest| rest.is_empty() || rest.starts_with('/'));
            if let Some(rest) = here {
                let path = rest.trim_matches('/');
                if !self.pages.contains(path) {
                    bad.push(format!("{page}: {href} is not a page of this version"));
                }
            } else if let Some(rest) = target.strip_prefix("/docs/") {
                let product = rest.split('/').next().unwrap_or("");
                if !product.is_empty() && !self.products.contains(product) {
                    bad.push(format!(
                        "{page}: {href} links to docs of an unknown product"
                    ));
                }
            }
        }
        done(bad)
    }
}

/// The version's size: file count and bytes, and the sidebar's link count.
///
/// # Errors
/// Each limit passed.
pub fn sizes(files: usize, bytes: u64, nav_links: usize) -> Result<(), String> {
    let mut bad = Vec::new();
    if files > MAX_FILES {
        bad.push(format!("{files} files: the limit is {MAX_FILES}"));
    }
    if bytes > MAX_BYTES {
        bad.push(format!("{bytes} bytes: the limit is {MAX_BYTES}"));
    }
    if nav_links > MAX_NAV_LINKS {
        bad.push(format!(
            "{nav_links} sidebar links: the limit is {MAX_NAV_LINKS}"
        ));
    }
    done(bad)
}

/// The search corpus holds one document per page.
///
/// # Errors
/// A different count.
pub fn search_count(docs: usize, pages: usize) -> Result<(), String> {
    if docs == pages {
        Ok(())
    } else {
        Err(format!("search corpus: {docs} documents for {pages} pages"))
    }
}

#[cfg(test)]
mod tests {
    use super::{paths, sanitized, search_count, sizes, Links, MAX_FILES};
    use std::collections::BTreeSet;

    #[test]
    fn policy_html_with_heading_anchors_passes() {
        let html = vyasa_themes::sanitize_docs_html(
            r##"<h2 id="vy-h-1">"A"</h2><p><a href="#vy-h-1">up</a></p>"##,
        );
        assert!(html.contains("id=\"vy-h-1\""), "{html}");
        assert_eq!(sanitized("pages/a.html", &html), Ok(()));
    }

    #[test]
    fn html_the_policy_changes_fails_with_where() {
        let err = sanitized("nav/x.html", r#"<p>a</p><div id="x">b</div>"#)
            .err()
            .unwrap_or_default();
        assert!(err.starts_with("nav/x.html: not a fixed point"), "{err}");
        assert!(err.contains("at byte 17"), "{err}");
        assert!(err.contains("pl-x"), "{err}");
    }

    #[test]
    fn duplicate_and_reserved_paths_fail() {
        assert!(paths(["", "a", "a/b"]).is_ok());
        let err = paths(["a", "_search", "a"]).err().unwrap_or_default();
        assert_eq!(
            err,
            "_search: a page path starting with `_` is reserved\na: two pages have this path"
        );
        assert!(paths(["index"]).is_err_and(|e| e.contains("`index` is reserved")));
        assert!(paths(["index-page", "guides/index"]).is_ok());
    }

    #[test]
    fn links_into_the_version_must_be_pages() {
        let pages: BTreeSet<String> = ["", "guides", "guides/install"].map(str::to_owned).into();
        let products: BTreeSet<String> = ["engine", "platform"].map(str::to_owned).into();
        let links = Links {
            base: "/docs/engine/0-3",
            pages: &pages,
            products: &products,
        };
        let ok = r#"<a href="/docs/engine/0-3">r</a><a href="/docs/engine/0-3/guides/install#x">i</a>
            <a href="/docs/engine/0-3/guides/?a=1&amp;b=2">g</a><a href="/docs/platform/1-0/x">p</a>
            <a href="/docs/engine/0-2/old">older version</a><a href="https://example.com/">e</a>
            <a href="/docs/engine/0-30/x">a longer version</a>"#;
        assert_eq!(links.check("p", ok), Ok(()));
        let bad = r#"<a href="/docs/engine/0-3/nope">n</a><a href="/docs/sarathi/x">s</a>"#;
        assert_eq!(
            links.check("p", bad),
            Err("p: /docs/engine/0-3/nope is not a page of this version\n\
                 p: /docs/sarathi/x links to docs of an unknown product"
                .to_owned())
        );
    }

    #[test]
    fn limits_fail_the_build() {
        assert!(sizes(10, 10, 10).is_ok());
        assert!(sizes(MAX_FILES + 1, 10, 10).is_err_and(|e| e.contains("files")));
        assert!(sizes(1, 10, 1_501).is_err_and(|e| e.contains("sidebar")));
    }

    #[test]
    fn the_corpus_has_one_document_per_page() {
        assert!(search_count(3, 3).is_ok());
        assert!(search_count(2, 3).is_err_and(|e| e.contains("2 documents for 3 pages")));
    }
}
