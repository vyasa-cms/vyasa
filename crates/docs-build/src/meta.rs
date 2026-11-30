//! Page meta a site shows around a bundled page's body: breadcrumbs and previous/next in reading order. The rules are
//! the docs plugin's sidebar and pager (`plugins/docs/src/nav.rs`): reading order is the sidebar's depth-first order,
//! hidden pages are left out, and a page that is only a list of its children (cards) has Next after its subtree.

use serde_json::{json, Value};

/// What meta needs of one page.
#[derive(Debug, Clone)]
pub struct Node {
    /// Below the version root (`guides/install`); empty for the root.
    pub path: String,
    /// The parent's path; `None` for the root.
    pub parent: Option<String>,
    /// The title the sidebar shows.
    pub title: String,
    /// The page's URL.
    pub url: String,
    /// Sibling order.
    pub order: i32,
    /// Left out of the sidebar (and of reading order).
    pub hide: bool,
    /// Only a list of its children.
    pub cards: bool,
}

fn children<'a>(nodes: &'a [Node], parent: &str) -> Vec<&'a Node> {
    let mut kids: Vec<&Node> = nodes
        .iter()
        .filter(|n| n.parent.as_deref() == Some(parent) && !n.hide)
        .collect();
    kids.sort_by(|a, b| (a.order, &a.path).cmp(&(b.order, &b.path)));
    kids
}

fn walk<'a>(nodes: &'a [Node], parent: &str, out: &mut Vec<&'a Node>) {
    for k in children(nodes, parent) {
        out.push(k);
        walk(nodes, &k.path, out);
    }
}

/// Reading order: the sidebar's pages, depth first. The root is not in it.
#[must_use]
pub fn reading_order(nodes: &[Node]) -> Vec<&Node> {
    let mut out = Vec::new();
    walk(nodes, "", &mut out);
    out
}

fn is_below(path: &str, ancestor: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn link(n: &Node) -> Value {
    json!({ "path": n.path, "title": n.title, "url": n.url })
}

/// `{"prev": .., "next": ..}` for `path` (each a link or null); both null for a page not in reading order.
#[must_use]
pub fn pager(order: &[&Node], path: &str) -> Value {
    let Some(i) = order.iter().position(|n| n.path == path) else {
        return json!({ "prev": null, "next": null });
    };
    let prev = i.checked_sub(1).and_then(|p| order.get(p)).map(|n| link(n));
    let next = if order[i].cards {
        order.iter().skip(i + 1).find(|n| !is_below(&n.path, path))
    } else {
        order.get(i + 1)
    };
    json!({ "prev": prev, "next": next.map(|n| link(n)) })
}

/// Links from the root down to (not including) `path`.
#[must_use]
pub fn breadcrumbs(nodes: &[Node], path: &str) -> Vec<Value> {
    let by_path = |p: &str| nodes.iter().find(|n| n.path == p);
    let mut out = Vec::new();
    let mut at = by_path(path).and_then(|n| n.parent.clone());
    while let Some(p) = at {
        let Some(n) = by_path(&p) else { break };
        out.push(link(n));
        at = n.parent.clone();
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::{breadcrumbs, pager, reading_order, Node};

    fn node(path: &str, parent: Option<&str>, order: i32, hide: bool, cards: bool) -> Node {
        Node {
            path: path.to_owned(),
            parent: parent.map(str::to_owned),
            title: path.to_owned(),
            url: format!("/d/{path}"),
            order,
            hide,
            cards,
        }
    }

    fn tree() -> Vec<Node> {
        vec![
            node("", None, 0, false, false),
            node("b", Some(""), 2, false, false),
            node("a", Some(""), 1, false, true),
            node("a/x", Some("a"), 1, false, false),
            node("a/h", Some("a"), 0, true, false),
            node("c", Some(""), 3, false, false),
        ]
    }

    #[test]
    fn order_is_depth_first_without_hidden_pages() {
        let t = tree();
        let paths: Vec<&str> = reading_order(&t).iter().map(|n| n.path.as_str()).collect();
        assert_eq!(paths, ["a", "a/x", "b", "c"]);
    }

    #[test]
    fn a_cards_page_skips_its_subtree_for_next() {
        let t = tree();
        let order = reading_order(&t);
        let p = pager(&order, "a");
        assert_eq!(p["prev"], serde_json::Value::Null);
        assert_eq!(p["next"]["path"], "b");
        let p = pager(&order, "a/x");
        assert_eq!(
            (p["prev"]["path"].as_str(), p["next"]["path"].as_str()),
            (Some("a"), Some("b"))
        );
        assert_eq!(pager(&order, "a/h")["next"], serde_json::Value::Null);
    }

    #[test]
    fn breadcrumbs_run_from_the_root() {
        let t = tree();
        let crumbs: Vec<String> = breadcrumbs(&t, "a/x")
            .iter()
            .map(|c| c["url"].as_str().unwrap_or("").to_owned())
            .collect();
        assert_eq!(crumbs, ["/d/", "/d/a"]);
        assert!(breadcrumbs(&t, "").is_empty());
    }
}
