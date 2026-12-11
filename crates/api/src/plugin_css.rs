//! A plugin's stylesheet only on the pages that show the plugin.
//!
//! Every enabled plugin's stylesheet used to be linked from every public
//! page. On a site with the docs plugin that was a render-blocking request
//! on the home page and the blog for a stylesheet none of their rules
//! matched. What a plugin puts on a page arrives marked: a block as
//! `data-block="<kind>"`, a section as `data-plugin="<kind>"`. So the head
//! links each stylesheet between two comments, and the finished page keeps
//! a span only when the page carries one of that plugin's marks.
//!
//! The stylesheet stays on every page for a plugin that writes markup
//! without a mark, or that has no marked surface at all (a plugin that
//! only restyles the site): one whose page-HTML, content or comment filter
//! has changed what it was given since the plugin was loaded, or that
//! declares neither a block nor a section. A page that
//! is not finished here (the markers left in) links every stylesheet, as
//! before.

use std::collections::HashSet;

use crate::state::AppState;

/// Opens the span of one plugin's stylesheet link, before its id.
const OPEN: &str = "<!--vy-plugin-css ";
/// Closes it.
pub(crate) const CLOSE: &str = "<!--/vy-plugin-css-->";

/// The comment that opens `plugin_id`'s span.
pub(crate) fn open_marker(plugin_id: i64) -> String {
    format!("{OPEN}{plugin_id}-->")
}

/// Drops the stylesheet links of plugins the page does not show.
pub async fn scope(state: &AppState, html: String) -> String {
    if !html.contains(OPEN) {
        return html;
    }
    let shown = shown_kinds(&html);
    let mut keep: HashSet<i64> = HashSet::new();
    let mut marked: HashSet<i64> = HashSet::new();
    for (kind, plugin_id) in state.plugin_surface.section_owners().await {
        marked.insert(plugin_id);
        if shown.contains(&vyasa_themes::renderer::esc(&kind)) {
            keep.insert(plugin_id);
        }
    }
    for decl in state.plugin_blocks.all().await {
        marked.insert(decl.plugin_id);
        if shown.contains(&vyasa_themes::renderer::esc(&decl.kind)) {
            keep.insert(decl.plugin_id);
        }
    }
    // Every plugin is registered on the page, content and comment filters,
    // so the registration says nothing; a filter that has changed what it
    // was given has written markup without a mark.
    //
    // This set only knows what this process has seen. A comment body a
    // `comment-body` filter rewrote in an earlier process is stored with
    // that markup, and after a restart a page showing it drops the plugin's
    // stylesheet until the filter changes something again. The comment
    // sanitizer keeps only p/br/strong/em/code/a, so nothing a stylesheet
    // would style survives today; a filter whose output is stored must not
    // rely on this set to keep its CSS.
    let unmarked = state.hook_registry.rewriters().await;
    strip(&html, |id| {
        keep.contains(&id) || unmarked.contains(&id) || !marked.contains(&id)
    })
}

/// The `data-block` and `data-plugin` values on the page, as written
/// (escaped).
fn shown_kinds(html: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    for attr in ["data-block=\"", "data-plugin=\""] {
        let mut rest = html;
        while let Some(at) = rest.find(attr) {
            rest = &rest[at + attr.len()..];
            if let Some(end) = rest.find('"') {
                out.insert(rest[..end].to_owned());
                rest = &rest[end..];
            }
        }
    }
    out
}

/// `html` without the markers, and without the spans of plugins `keep`
/// refuses. A span that does not parse is left as written.
fn strip(html: &str, keep: impl Fn(i64) -> bool) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(OPEN) {
        out.push_str(&rest[..at]);
        let span = &rest[at..];
        let parsed = span[OPEN.len()..]
            .split_once("-->")
            .and_then(|(id, after)| {
                let id: i64 = id.parse().ok()?;
                let (link, tail) = after.split_once(CLOSE)?;
                Some((id, link, tail))
            });
        if let Some((id, link, tail)) = parsed {
            if keep(id) {
                out.push_str(link);
            }
            rest = tail;
        } else {
            out.push_str(OPEN);
            rest = &span[OPEN.len()..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::{open_marker, shown_kinds, strip, CLOSE};

    fn head(ids: &[i64]) -> String {
        let mut out = String::new();
        for id in ids {
            out.push_str(&open_marker(*id));
            out.push_str("<link rel=\"stylesheet\" href=\"/plugin-assets/p");
            out.push_str(&id.to_string());
            out.push_str(".css\">");
            out.push_str(CLOSE);
        }
        out
    }

    #[test]
    fn kept_links_lose_their_markers_and_the_rest_go() {
        let html = format!("<head>{}</head><body></body>", head(&[1, 2]));
        assert_eq!(
            strip(&html, |id| id == 2),
            "<head><link rel=\"stylesheet\" href=\"/plugin-assets/p2.css\"></head><body></body>"
        );
        assert_eq!(strip(&html, |_| false), "<head></head><body></body>");
    }

    #[test]
    fn a_broken_marker_is_left_as_written() {
        let html = "<!--vy-plugin-css x--><link><!--/vy-plugin-css-->";
        assert_eq!(strip(html, |_| false), html);
        let open = "<!--vy-plugin-css 3--><link>";
        assert_eq!(strip(open, |_| false), open);
    }

    #[test]
    fn the_page_s_block_and_section_marks_are_read() {
        let html = "<div class=\"vy-plugin-block\" data-block=\"docs/callout\"></div>\
                    <div class=\"vy-plugin-section\" data-plugin=\"docs/sidebar\"></div>";
        let shown = shown_kinds(html);
        assert!(shown.contains("docs/callout") && shown.contains("docs/sidebar"));
        assert_eq!(shown.len(), 2);
    }
}
