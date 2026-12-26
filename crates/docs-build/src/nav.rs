//! The sidebar a site shows beside a bundled page: `nav.json` (the whole tree), one `nav/<scope>.json` and
//! prerendered `nav/<scope>.html` per scope, and `nav/index.json`. A scope is a visible top-level page and the pages
//! below it; a site shows the scope of the page it serves, so a large version never sends its whole tree. The tree
//! rules are the docs plugin's sidebar (`plugins/docs/src/nav.rs`): hidden pages and what they hold are left out,
//! siblings by order, then path.

use serde_json::{json, Value};

use crate::meta::Index;

/// The sidebar tree below `parent`.
#[must_use]
pub fn tree(index: &Index<'_>, parent: &str) -> Vec<Value> {
    index
        .children(parent)
        .iter()
        .map(|n| {
            json!({ "path": n.path, "title": n.title, "url": n.url, "order": n.order,
                    "children": tree(index, &n.path) })
        })
        .collect()
}

/// One scope's files.
pub struct Scope {
    /// The scope's top-level path, also its file stem (`guides`).
    pub path: String,
    /// `nav/<scope>.json`: the scope page with its subtree.
    pub json: Value,
    /// `nav/<scope>.html`: the same tree as nested lists of links.
    pub html: String,
}

/// The scopes of a version, in sidebar order, and `nav/index.json`.
#[must_use]
pub fn scopes(index: &Index<'_>) -> (Vec<Scope>, Value) {
    let mut out = Vec::new();
    let mut listed = Vec::new();
    for n in index.children("") {
        let kids = tree(index, &n.path);
        let node = json!({ "path": n.path, "title": n.title, "url": n.url, "order": n.order, "children": kids });
        let mut html = String::from("<nav class=\"vy-docs-nav\"><ul>");
        item(&node, &mut html);
        html.push_str("</ul></nav>");
        listed.push(json!({ "scope": n.path, "title": n.title, "url": n.url, "prefix": n.path,
                           "file": format!("nav/{}.json", n.path), "html": format!("nav/{}.html", n.path) }));
        out.push(Scope {
            path: n.path.clone(),
            json: node,
            html,
        });
    }
    (out, json!({ "scopes": listed }))
}

fn item(node: &Value, html: &mut String) {
    html.push_str("<li><a href=\"");
    html.push_str(&escape(node["url"].as_str().unwrap_or_default()));
    // `rel` is the HTML policy's own default, written here so the policy adds nothing after `data-p`. `data-p` is the
    // last attribute, so a site marks the current page and its ancestors by replacing `data-p="<path>">`.
    html.push_str("\" rel=\"noopener noreferrer\" data-p=\"");
    html.push_str(&escape(node["path"].as_str().unwrap_or_default()));
    html.push_str("\">");
    html.push_str(&escape(node["title"].as_str().unwrap_or_default()));
    html.push_str("</a>");
    let kids = node["children"].as_array().map_or(&[][..], Vec::as_slice);
    if !kids.is_empty() {
        html.push_str("<ul>");
        for k in kids {
            item(k, html);
        }
        html.push_str("</ul>");
    }
    html.push_str("</li>");
}

/// Text and attribute escaping for the five HTML specials.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::Node;

    fn node(path: &str, parent: Option<&str>, order: i32, hide: bool) -> Node {
        Node {
            path: path.into(),
            parent: parent.map(Into::into),
            title: format!("T<{path}>"),
            url: format!("/docs/e/1/{path}"),
            order,
            hide,
            cards: false,
        }
    }

    #[test]
    fn one_scope_per_visible_top_level_page() {
        let nodes = [
            node("", None, 0, true),
            node("ref", Some(""), 2, false),
            node("guides", Some(""), 1, false),
            node("guides/b", Some("guides"), 2, false),
            node("guides/a", Some("guides"), 1, false),
            node("old", Some(""), 3, true),
        ];
        let (scopes, index) = scopes(&Index::new(&nodes));
        let names: Vec<&str> = scopes.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(names, ["guides", "ref"]);
        assert_eq!(index["scopes"][0]["file"], "nav/guides.json");
        assert_eq!(scopes[0].json["children"][0]["path"], "guides/a");
        assert_eq!(
            scopes[0].html,
            "<nav class=\"vy-docs-nav\"><ul><li><a href=\"/docs/e/1/guides\" rel=\"noopener noreferrer\" data-p=\"guides\">T&lt;guides&gt;</a><ul>\
             <li><a href=\"/docs/e/1/guides/a\" rel=\"noopener noreferrer\" data-p=\"guides/a\">T&lt;guides/a&gt;</a></li>\
             <li><a href=\"/docs/e/1/guides/b\" rel=\"noopener noreferrer\" data-p=\"guides/b\">T&lt;guides/b&gt;</a></li></ul></li></ul></nav>"
        );
    }
}
