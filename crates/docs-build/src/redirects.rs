//! `redirects.json`: old path -> page path inside one version, from each page's frontmatter `redirect_from`.
//!
//! `redirect_from` takes one path, a flow list (`[a, b]`) or a block list (`- a` lines below the key). A path is
//! below the version root (`guides/old`); a leading `/` or the version's own base (`/docs/engine/0-3/guides/old`) is
//! accepted and stripped. The docs plugin's frontmatter reader ignores list values, so the source is read here.

use std::collections::{BTreeMap, BTreeSet};

/// The `redirect_from` paths in a Markdown source's frontmatter, as written.
#[must_use]
pub fn from_source(md: &str) -> Vec<String> {
    let md = md.strip_prefix('\u{feff}').unwrap_or(md);
    let mut lines = md.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut in_list = false;
    for line in lines {
        let t = line.trim_end();
        if t == "---" || t == "..." {
            break;
        }
        if in_list {
            if let Some(item) = t.trim_start().strip_prefix("- ") {
                out.push(unquote(item));
                continue;
            }
            if t.starts_with(' ') || t.starts_with('\t') || t.is_empty() {
                continue;
            }
            in_list = false;
        }
        let Some((key, value)) = t.split_once(':') else {
            continue;
        };
        if key.trim().to_ascii_lowercase().replace('-', "_") != "redirect_from" {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            in_list = true;
        } else if let Some(flow) = value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
            out.extend(flow.split(',').map(unquote).filter(|s| !s.is_empty()));
        } else {
            out.push(unquote(value));
        }
    }
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|v| v.strip_suffix(q)) {
            return inner.to_owned();
        }
    }
    s.to_owned()
}

/// Collects redirects: `(page path, its redirect_from values)` -> old path to page path.
///
/// # Errors
/// An old path that is a page, starts with `_`, is empty, or is claimed by two pages.
pub fn collect<'a>(
    base: &str,
    pages: &BTreeSet<String>,
    from: impl IntoIterator<Item = (&'a str, Vec<String>)>,
) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    let mut errors = Vec::new();
    for (page, olds) in from {
        for old in olds {
            let rel = match old.strip_prefix(base) {
                Some(r) if r.is_empty() || r.starts_with('/') => r,
                _ => &old,
            }
            .trim_matches('/')
            .to_owned();
            if rel.is_empty() || rel.starts_with('_') || rel.contains("/_") {
                errors.push(format!("{page}: redirect_from {old:?} is not a page path"));
            } else if pages.contains(&rel) {
                errors.push(format!(
                    "{page}: redirect_from {old:?} is a page of this version"
                ));
            } else if let Some(other) = map.insert(rel.clone(), page.to_owned()) {
                errors.push(format!(
                    "redirect_from {rel:?} is claimed by {other} and {page}"
                ));
            }
        }
    }
    if errors.is_empty() {
        Ok(map)
    } else {
        Err(format!("redirects:\n{}", errors.join("\n")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_flow_and_block_lists() {
        assert_eq!(
            from_source("---\ntitle: x\nredirect_from: /a\n---\nbody"),
            ["/a"]
        );
        assert_eq!(
            from_source("---\nredirect_from: [a, 'b']\n---\n"),
            ["a", "b"]
        );
        assert_eq!(
            from_source("---\nredirect-from:\n  - a\n  - \"c d\"\ntitle: t\n---\n"),
            ["a", "c d"]
        );
        assert!(from_source("no frontmatter\nredirect_from: a").is_empty());
    }

    #[test]
    fn collect_strips_the_base_and_refuses_clashes() {
        let pages: BTreeSet<String> = ["new".to_owned(), "other".to_owned()].into();
        let ok = collect(
            "/docs/e/1",
            &pages,
            [("new", vec!["/docs/e/1/old/".to_owned()])],
        );
        assert_eq!(ok, Ok([("old".to_owned(), "new".to_owned())].into()));
        let clash = collect(
            "/docs/e/1",
            &pages,
            [
                ("new", vec!["x".to_owned()]),
                (
                    "other",
                    vec!["/x".to_owned(), "new".to_owned(), "_p".to_owned()],
                ),
            ],
        );
        let e = clash.err().unwrap_or_default();
        assert!(e.contains("claimed by new and other"), "{e}");
        assert!(e.contains("is a page of this version"), "{e}");
        assert!(e.contains("\"_p\" is not a page path"), "{e}");
    }
}
