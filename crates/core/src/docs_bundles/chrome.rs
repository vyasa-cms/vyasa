//! What a site's docs layout shows around a bundled page: sidebar, version switcher, older-version banner and its
//! canonical, contents list, pager, breadcrumbs and edit link. The markup and its classes are the docs plugin's
//! (`plugins/docs/src/nav.rs`), so a theme styled for the plugin's pages styles these too.
//!
//! Bundles are immutable, so nothing here comes from a bundle's own idea of the other versions: the switcher and the
//! banner are built from the site's channels at serve time, and a link to another version goes to the same page when
//! that version's bundle has it, else to that version's root.

use std::fmt::Write as _;

use serde_json::Value;

use super::cache::Page;
use super::channels::Channel;

/// One bundled page and what its chrome is built from.
pub struct Context<'a> {
    /// The product (`engine`).
    pub product: &'a str,
    /// The channel served.
    pub channel: &'a Channel,
    /// Every channel of the product, in switcher order.
    pub channels: &'a [Channel],
    /// The page's path below the version root; empty for the root.
    pub path: &'a str,
    /// The page.
    pub page: &'a Page,
    /// The page's sidebar as the bundle holds it, unmarked ([`super::Cache::sidebar`]).
    pub sidebar: &'a str,
    /// Whether the bundle `.0` (unpacked on this node) has a page at `.1`.
    pub has_page: &'a dyn Fn(&str, &str) -> bool,
}

/// The pieces of a docs page's layout, each ready-made HTML (empty when there is nothing to show).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chrome {
    /// The page title.
    pub title: String,
    /// The page excerpt, for the description meta.
    pub description: String,
    /// The page asks to be kept out of search engines.
    pub noindex: bool,
    /// The sidebar, the current page and its ancestors marked.
    pub sidebar: String,
    /// The version switcher; empty with one served version.
    pub switcher: String,
    /// "On this page": h2 and h3, empty with fewer than two.
    pub toc: String,
    /// Previous and next in reading order.
    pub pager: String,
    /// The trail to the page, then its title as the page heading.
    pub breadcrumbs: String,
    /// The note on a version that is not the latest.
    pub banner: String,
    /// "Edit this page", when the page has a source.
    pub edit: String,
    /// The same page in the latest version, when this is an older one and the latest has it.
    pub canonical_path: Option<String>,
}

/// Text and attribute escaping for the five HTML specials, as the bundle builder escapes.
#[must_use]
pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// `/docs/{product}/{slug}` or `/docs/{product}/{slug}/{path}`.
#[must_use]
pub fn address(product: &str, slug: &str, path: &str) -> String {
    if path.is_empty() {
        format!("/docs/{product}/{slug}")
    } else {
        format!("/docs/{product}/{slug}/{path}")
    }
}

/// The chrome of one page.
#[must_use]
pub fn chrome(cx: &Context<'_>) -> Chrome {
    let meta = &cx.page.meta;
    let title = text(&meta["title"]).to_owned();
    let latest = cx
        .channels
        .iter()
        .find(|c| c.latest && c.active_bundle.is_some());
    let older = latest.filter(|l| l.slug != cx.channel.slug);
    let canonical_path = older.and_then(|l| {
        let id = l.active_bundle.as_deref()?;
        (cx.has_page)(id, cx.path).then(|| address(cx.product, &l.slug, cx.path))
    });
    Chrome {
        description: text(&meta["excerpt"]).to_owned(),
        noindex: meta["noindex"] == true,
        sidebar: sidebar(cx.sidebar, cx.path, &crumb_paths(meta)),
        switcher: switcher(cx),
        toc: toc(&meta["toc"]),
        pager: pager(&meta["pager"]),
        breadcrumbs: breadcrumbs(&meta["breadcrumbs"], &title),
        banner: older.map_or_else(String::new, |l| banner(cx, l)),
        edit: edit(&meta["edit_url"]),
        canonical_path,
        title,
    }
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn crumb_paths(meta: &Value) -> Vec<String> {
    meta["breadcrumbs"]
        .as_array()
        .map(|a| a.iter().map(|c| text(&c["path"]).to_owned()).collect())
        .unwrap_or_default()
}

/// Marks the link to `path` as current and the links to its ancestors as open: each link ends in `data-p="<path>">`.
fn sidebar(html: &str, path: &str, ancestors: &[String]) -> String {
    let mut out = html.replacen(
        &format!(" data-p=\"{}\">", escape(path)),
        &format!(
            " data-p=\"{}\" class=\"is-current\" aria-current=\"page\">",
            escape(path)
        ),
        1,
    );
    for a in ancestors {
        out = out.replacen(
            &format!(" data-p=\"{}\">", escape(a)),
            &format!(" data-p=\"{}\" class=\"is-open\">", escape(a)),
            1,
        );
    }
    out
}

/// The link from this page to `channel`: the same page when its bundle has it, else its root.
fn counterpart(cx: &Context<'_>, channel: &Channel) -> String {
    let same = channel
        .active_bundle
        .as_deref()
        .is_some_and(|id| (cx.has_page)(id, cx.path));
    address(cx.product, &channel.slug, if same { cx.path } else { "" })
}

fn switcher(cx: &Context<'_>) -> String {
    let served: Vec<&Channel> = cx
        .channels
        .iter()
        .filter(|c| c.active_bundle.is_some())
        .collect();
    if served.len() < 2 {
        return String::new();
    }
    let mut out = String::from(
        "<div class=\"docs-versions\"><span class=\"docs-versions__label\">Version</span><ul>",
    );
    for c in served {
        let current = c.slug == cx.channel.slug;
        let _ = write!(
            out,
            "<li><a class=\"docs-versions__link{}\" href=\"{}\"{}>{}</a></li>",
            if current { " is-current" } else { "" },
            escape(&counterpart(cx, c)),
            if current {
                " aria-current=\"true\""
            } else {
                ""
            },
            escape(&c.label)
        );
    }
    out.push_str("</ul></div>");
    out
}

fn banner(cx: &Context<'_>, latest: &Channel) -> String {
    format!(
        "<div class=\"docs-banner\" role=\"note\"><span>You are reading the documentation for <strong>{}</strong>.\
         </span> <a href=\"{}\">Go to {}</a></div>",
        escape(&cx.channel.label),
        escape(&counterpart(cx, latest)),
        escape(&latest.label)
    )
}

fn toc(toc: &Value) -> String {
    let items: Vec<&Value> = toc
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|t| matches!(t["level"].as_u64(), Some(2 | 3)))
                .collect()
        })
        .unwrap_or_default();
    if items.len() < 2 {
        return String::new();
    }
    let mut out = String::from(
        "<details class=\"docs-toc__drawer\" open><summary class=\"docs-toc__toggle\">On this page</summary>\
         <nav class=\"docs-toc\" aria-label=\"On this page\"><ol>",
    );
    for t in items {
        let anchor = text(&t["anchor"]);
        let href = if anchor.starts_with('#') {
            escape(anchor)
        } else {
            format!("#{}", escape(anchor))
        };
        let _ = write!(
            out,
            "<li class=\"docs-toc__l{}\"><a href=\"{href}\">{}</a></li>",
            t["level"].as_u64().unwrap_or(2),
            escape(text(&t["text"]))
                .replace("&lt;code&gt;", "<code>")
                .replace("&lt;/code&gt;", "</code>")
        );
    }
    out.push_str("</ol></nav></details>");
    out
}

fn pager(pager: &Value) -> String {
    let link = |n: &Value, rel: &str, word: &str| {
        n.is_object().then(|| {
            format!(
                "<a class=\"docs-pager__link docs-pager__{rel}\" rel=\"{rel}\" href=\"{}\">\
                 <span class=\"docs-pager__hint\">{word}</span><span class=\"docs-pager__title\">{}</span></a>",
                escape(text(&n["url"])),
                escape(text(&n["title"]))
            )
        })
    };
    let prev = link(&pager["prev"], "prev", "Previous");
    let next = link(&pager["next"], "next", "Next");
    if prev.is_none() && next.is_none() {
        return String::new();
    }
    format!(
        "<nav class=\"docs-pager\" aria-label=\"Pager\">{}{}</nav>",
        prev.unwrap_or_default(),
        next.unwrap_or_default()
    )
}

fn breadcrumbs(crumbs: &Value, title: &str) -> String {
    let mut out = String::from("<nav class=\"docs-crumbs\" aria-label=\"Breadcrumb\"><ol>");
    for c in crumbs.as_array().map_or(&[][..], Vec::as_slice) {
        let _ = write!(
            out,
            "<li><a href=\"{}\">{}</a></li>",
            escape(text(&c["url"])),
            escape(text(&c["title"]))
        );
    }
    let title = escape(title);
    let _ = write!(
        out,
        "<li aria-current=\"page\">{title}</li></ol></nav><h1 class=\"docs-title\">{title}</h1>"
    );
    out
}

fn edit(url: &Value) -> String {
    let url = text(url);
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return String::new();
    }
    format!(
        "<p class=\"docs-edit\"><a href=\"{}\" rel=\"noopener\">Edit this page</a></p>",
        escape(url)
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn channel(slug: &str, latest: bool, bundle: Option<&str>) -> Channel {
        Channel {
            slug: slug.into(),
            label: slug.replace('-', "."),
            position: 0,
            latest,
            active_bundle: bundle.map(Into::into),
            frozen: false,
        }
    }

    const NAV: &str = "<nav class=\"vy-docs-nav\"><ul><li><a href=\"/docs/e/0-3/g\" data-p=\"g\">G</a><ul>\
                       <li><a href=\"/docs/e/0-3/g/a\" data-p=\"g/a\">A</a></li>\
                       <li><a href=\"/docs/e/0-3/g/ab\" data-p=\"g/ab\">AB</a></li></ul></li></ul></nav>";

    fn page() -> Page {
        Page {
            html: "<p>body</p>".into(),
            meta: json!({
                "title": "A <b>", "excerpt": "about a", "noindex": false,
                "toc": [{"level": 2, "anchor": "#vy-h-1", "text": "One <code>x</code>"},
                        {"level": 4, "anchor": "#vy-h-2", "text": "deep"},
                        {"level": 3, "anchor": "vy-h-3", "text": "Two"}],
                "breadcrumbs": [{"path": "", "title": "Engine", "url": "/docs/e/0-3"},
                                {"path": "g", "title": "G", "url": "/docs/e/0-3/g"}],
                "pager": {"prev": {"path": "g", "title": "G", "url": "/docs/e/0-3/g"}, "next": null},
                "edit_url": "https://github.com/o/r/edit/main/docs/g/a.md",
            }),
        }
    }

    fn render(current: &str, channels: &[Channel], latest_has: bool) -> Chrome {
        let page = page();
        let channel = channels
            .iter()
            .find(|c| c.slug == current)
            .expect("current channel");
        let has =
            move |id: &str, path: &str| id != "latest-bundle" || latest_has || path.is_empty();
        chrome(&Context {
            product: "e",
            channel,
            channels,
            path: "g/a",
            page: &page,
            sidebar: NAV,
            has_page: &has,
        })
    }

    #[test]
    fn the_latest_version_has_no_banner_and_no_foreign_canonical() {
        let chans = [channel("0-3", true, Some("latest-bundle"))];
        let c = render("0-3", &chans, true);
        assert_eq!(c.title, "A <b>");
        assert_eq!(c.description, "about a");
        assert!(!c.noindex);
        assert!(c.banner.is_empty() && c.canonical_path.is_none());
        assert!(c.switcher.is_empty(), "one version: no switcher");
        assert!(c.sidebar.contains(
            "href=\"/docs/e/0-3/g/a\" data-p=\"g/a\" class=\"is-current\" aria-current=\"page\">A</a>"
        ));
        assert!(c.sidebar.contains("data-p=\"g\" class=\"is-open\">G</a>"));
        assert!(
            c.sidebar.contains("data-p=\"g/ab\">AB</a>"),
            "a path that only starts like the current one stays unmarked"
        );
        assert_eq!(
            c.breadcrumbs,
            "<nav class=\"docs-crumbs\" aria-label=\"Breadcrumb\"><ol><li><a href=\"/docs/e/0-3\">Engine</a></li>\
             <li><a href=\"/docs/e/0-3/g\">G</a></li><li aria-current=\"page\">A &lt;b&gt;</li></ol></nav>\
             <h1 class=\"docs-title\">A &lt;b&gt;</h1>"
        );
        assert_eq!(
            c.toc,
            "<details class=\"docs-toc__drawer\" open><summary class=\"docs-toc__toggle\">On this page</summary>\
             <nav class=\"docs-toc\" aria-label=\"On this page\"><ol><li class=\"docs-toc__l2\"><a href=\"#vy-h-1\">\
             One <code>x</code></a></li><li class=\"docs-toc__l3\"><a href=\"#vy-h-3\">Two</a></li></ol></nav></details>"
        );
        assert!(c.pager.contains("rel=\"prev\" href=\"/docs/e/0-3/g\""));
        assert!(!c.pager.contains("rel=\"next\""));
        assert!(c
            .edit
            .contains("href=\"https://github.com/o/r/edit/main/docs/g/a.md\""));
    }

    #[test]
    fn an_older_version_points_at_the_same_page_in_the_latest() {
        let chans = [
            channel("0-4", true, Some("latest-bundle")),
            channel("0-3", false, Some("old-bundle")),
            channel("0-2", false, None),
        ];
        let c = render("0-3", &chans, true);
        assert_eq!(c.canonical_path.as_deref(), Some("/docs/e/0-4/g/a"));
        assert!(c.banner.contains("<strong>0.3</strong>"));
        assert!(c.banner.contains("href=\"/docs/e/0-4/g/a\">Go to 0.4</a>"));
        assert_eq!(
            c.switcher,
            "<div class=\"docs-versions\"><span class=\"docs-versions__label\">Version</span><ul>\
             <li><a class=\"docs-versions__link\" href=\"/docs/e/0-4/g/a\">0.4</a></li>\
             <li><a class=\"docs-versions__link is-current\" href=\"/docs/e/0-3/g/a\" aria-current=\"true\">0.3</a></li>\
             </ul></div>",
            "a channel serving nothing is not offered"
        );
    }

    #[test]
    fn a_page_the_latest_lacks_links_its_root_and_keeps_its_own_canonical() {
        let chans = [
            channel("0-4", true, Some("latest-bundle")),
            channel("0-3", false, Some("old-bundle")),
        ];
        let c = render("0-3", &chans, false);
        assert!(c.canonical_path.is_none());
        assert!(c.banner.contains("href=\"/docs/e/0-4\">Go to 0.4</a>"));
        assert!(c.switcher.contains("href=\"/docs/e/0-4\">0.4</a>"));
    }

    #[test]
    fn short_lists_and_unsafe_links_show_nothing() {
        assert!(toc(&json!([{"level": 2, "anchor": "#a", "text": "only"}])).is_empty());
        assert!(pager(&json!({"prev": null, "next": null})).is_empty());
        assert!(edit(&json!("javascript:alert(1)")).is_empty());
        assert!(edit(&Value::Null).is_empty());
    }
}
