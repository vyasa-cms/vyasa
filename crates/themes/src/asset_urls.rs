//! Versioned URLs for the files a page loads from this origin.
//!
//! A theme's fonts and pictures are addressed by path
//! (`/theme-assets/fonts/text.woff2`), so the server could only let a
//! browser keep them for a minute and then revalidate: the same URL might
//! name another file after a theme change. Every page view of a site with
//! three web fonts paid three revalidations for it, and a CDN never held
//! them. Adding the file's content hash as `?v=` makes the URL name one
//! file for good, so its response can be cached for a year; the server
//! keeps the short policy for any other `v` (or none).
//!
//! The rewrite runs on the finished page, not in a template, for the same
//! reason the colour-scheme script is added there: a theme's own copy of
//! `base.html` prints the plain URLs and must get the benefit too. The
//! template text itself is left alone, which also keeps the exact built-in
//! script tag that unsigned themes may carry.

use std::sync::OnceLock;

/// A file a theme bundles and the version its URLs carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeFileVersion {
    /// Path under `/theme-assets/` (`fonts/text.woff2`).
    pub path: String,
    /// The value of `?v=`: a prefix of the file's SHA-256, in hex.
    pub version: String,
}

/// How a page links the site's custom stylesheet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CustomCssLink {
    /// As the template wrote it. Previews and standalone pages, which do
    /// not look the stylesheet up.
    #[default]
    Plain,
    /// No link: the site has no custom CSS, so the request (render-blocking,
    /// for an empty file) is not made at all.
    Omit,
    /// `/custom.css?v=<version>`, which the server caches for good while
    /// `version` is the hash of the current stylesheet.
    Versioned(String),
}

/// The tag the built-in base template prints, and theme copies of it keep.
pub const CUSTOM_CSS_TAG: &str = "<link rel=\"stylesheet\" href=\"/custom.css\">";

/// The built-in components script as templates name it.
const COMPONENTS_SRC: &str = "src=\"/theme-assets/components.js\"";

/// FNV-1a over `bytes`: fixed by definition, so a URL built from it does
/// not move with the Rust toolchain.
#[must_use]
pub fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The version `/theme-assets/components.js` is linked with: a hash of
/// the script, so the server may cache the response for good.
#[must_use]
pub fn components_js_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION.get_or_init(|| format!("{:x}", fnv1a(crate::sections::COMPONENTS_JS.as_bytes())))
}

/// Links the components script with its version. Only the first plain
/// link changes: it is the head's, and a page loads the script once.
#[must_use]
pub fn version_components_js(html: String) -> String {
    if !html.contains(COMPONENTS_SRC) {
        return html;
    }
    html.replacen(
        COMPONENTS_SRC,
        &format!(
            "src=\"/theme-assets/components.js?v={}\"",
            components_js_version()
        ),
        1,
    )
}

/// Drops or versions the custom stylesheet's link, as `link` says.
///
/// Only the first exact [`CUSTOM_CSS_TAG`] changes: that is the head's,
/// and an entry's body cannot hold a `<link>`. A theme that wrote the tag
/// another way keeps it unchanged, which loads the stylesheet as before.
#[must_use]
pub fn apply_custom_css_link(html: String, link: &CustomCssLink) -> String {
    match link {
        CustomCssLink::Plain => html,
        CustomCssLink::Omit => html.replacen(CUSTOM_CSS_TAG, "", 1),
        CustomCssLink::Versioned(v) => html.replacen(
            CUSTOM_CSS_TAG,
            &format!("<link rel=\"stylesheet\" href=\"/custom.css?v={v}\">"),
            1,
        ),
    }
}

/// Adds `?v=<version>` to every URL of a bundled file in `text`.
///
/// Matches `/theme-assets/<path>` anywhere (so `https://site/theme-assets/…`
/// too), and with `relative` also `url(<path>)` with or without quotes,
/// which is how a theme stylesheet served from `/theme-assets/` names a
/// file beside it. A URL that already carries a query or continues into a
/// longer path is left as written.
#[must_use]
pub fn version_theme_urls(text: &str, files: &[ThemeFileVersion], relative: bool) -> String {
    if files.is_empty() {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    for f in files {
        out = append_version(
            &out,
            &format!("/theme-assets/{}", f.path),
            &f.version,
            |_| true,
        );
        if relative {
            out = append_version(&out, &f.path, &f.version, |before| {
                ["url(", "url(\"", "url('"]
                    .iter()
                    .any(|p| before.ends_with(p))
            });
        }
    }
    out
}

/// `text` with `?v=<version>` after each `needle` that ends a URL and
/// whose preceding text `prefix_ok` accepts.
fn append_version(
    text: &str,
    needle: &str,
    version: &str,
    prefix_ok: impl Fn(&str) -> bool,
) -> String {
    if !text.contains(needle) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 32);
    let mut rest = text;
    while let Some(at) = rest.find(needle) {
        out.push_str(&rest[..at]);
        let accepted = prefix_ok(&out);
        out.push_str(needle);
        rest = &rest[at + needle.len()..];
        let ends = rest
            .chars()
            .next()
            .is_none_or(|c| matches!(c, '"' | '\'' | ')' | '>' | ',' | ';') || c.is_whitespace());
        if accepted && ends {
            out.push_str("?v=");
            out.push_str(version);
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Vec<ThemeFileVersion> {
        vec![
            ThemeFileVersion {
                path: "fonts/text.woff2".into(),
                version: "0123456789abcdef".into(),
            },
            ThemeFileVersion {
                path: "images/logo.svg".into(),
                version: "fedcba9876543210".into(),
            },
        ]
    }

    #[test]
    fn page_urls_of_bundled_files_gain_their_version() {
        let html = "<link rel=\"preload\" href=\"/theme-assets/fonts/text.woff2\" as=\"font\">\
                    <img src='https://example.com/theme-assets/images/logo.svg'>\
                    <style>@font-face{src:url(/theme-assets/fonts/text.woff2)}</style>";
        let out = version_theme_urls(html, &files(), false);
        assert!(
            out.contains("href=\"/theme-assets/fonts/text.woff2?v=0123456789abcdef\""),
            "{out}"
        );
        assert!(
            out.contains("/theme-assets/images/logo.svg?v=fedcba9876543210'"),
            "{out}"
        );
        assert!(
            out.contains("url(/theme-assets/fonts/text.woff2?v=0123456789abcdef)"),
            "{out}"
        );
    }

    #[test]
    fn a_url_with_a_query_or_a_longer_path_is_left_alone() {
        let html = "<a href=\"/theme-assets/fonts/text.woff2?v=old\"></a>\
                    <a href=\"/theme-assets/fonts/text.woff2.bak\"></a>\
                    <a href=\"/theme-assets/images/logo.svg/x\"></a>\
                    <a href=\"/theme-assets/images/other.svg\"></a>";
        assert_eq!(version_theme_urls(html, &files(), false), html);
    }

    #[test]
    fn a_stylesheet_s_relative_urls_are_versioned_only_with_relative() {
        let css = "a{background:url(images/logo.svg)}b{src:url(\"fonts/text.woff2\")}\
                   c{content:\"fonts/text.woff2\"}";
        assert_eq!(version_theme_urls(css, &files(), false), css);
        let out = version_theme_urls(css, &files(), true);
        assert!(
            out.contains("url(images/logo.svg?v=fedcba9876543210)"),
            "{out}"
        );
        assert!(
            out.contains("url(\"fonts/text.woff2?v=0123456789abcdef\")"),
            "{out}"
        );
        assert!(out.contains("content:\"fonts/text.woff2\""), "{out}");
    }

    #[test]
    fn versioning_twice_changes_nothing_more() {
        let html = "<link href=\"/theme-assets/fonts/text.woff2\">";
        let once = version_theme_urls(html, &files(), true);
        assert_eq!(version_theme_urls(&once, &files(), true), once);
    }

    #[test]
    fn the_custom_css_link_is_dropped_versioned_or_kept() {
        let html = format!("<head>{CUSTOM_CSS_TAG}</head>");
        assert_eq!(
            apply_custom_css_link(html.clone(), &CustomCssLink::Omit),
            "<head></head>"
        );
        assert_eq!(
            apply_custom_css_link(html.clone(), &CustomCssLink::Versioned("abc".into())),
            "<head><link rel=\"stylesheet\" href=\"/custom.css?v=abc\"></head>"
        );
        assert_eq!(
            apply_custom_css_link(html.clone(), &CustomCssLink::Plain),
            html
        );
    }

    #[test]
    fn the_components_script_is_linked_with_its_hash() {
        let html = "<script src=\"/theme-assets/components.js\" defer></script>".to_owned();
        let out = version_components_js(html);
        let v = components_js_version();
        assert!(
            !v.is_empty() && v.chars().all(|c| c.is_ascii_hexdigit()),
            "{v}"
        );
        assert_eq!(
            out,
            format!("<script src=\"/theme-assets/components.js?v={v}\" defer></script>")
        );
    }
}
