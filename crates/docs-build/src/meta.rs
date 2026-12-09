//! Page meta a site shows around a bundled page's body: breadcrumbs and previous/next in reading order. The rules are
//! the docs plugin's sidebar and pager (`plugins/docs/src/nav.rs`): reading order is the sidebar's depth-first order,
//! hidden pages are left out, and a page that is only a list of its children (cards) has Next after its subtree.

use std::collections::HashMap;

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

/// The pages of a version indexed once, so the sidebar, breadcrumbs and pager cost O(pages) in all, not O(pages) each.
pub struct Index<'a> {
    by_path: HashMap<&'a str, &'a Node>,
    /// Visible children by parent path, by order, then path.
    kids: HashMap<&'a str, Vec<&'a Node>>,
    /// Reading order: the sidebar's pages, depth first; the root is not in it.
    order: Vec<&'a Node>,
    /// A page's place in `order`.
    at: HashMap<&'a str, usize>,
}

impl<'a> Index<'a> {
    /// Indexes `nodes`.
    #[must_use]
    pub fn new(nodes: &'a [Node]) -> Self {
        let mut kids: HashMap<&str, Vec<&Node>> = HashMap::new();
        for n in nodes.iter().filter(|n| !n.hide) {
            if let Some(parent) = n.parent.as_deref() {
                kids.entry(parent).or_default().push(n);
            }
        }
        for list in kids.values_mut() {
            list.sort_by(|a, b| (a.order, &a.path).cmp(&(b.order, &b.path)));
        }
        let mut index = Self {
            by_path: nodes.iter().map(|n| (n.path.as_str(), n)).collect(),
            kids,
            order: Vec::new(),
            at: HashMap::new(),
        };
        // Depth first without recursion: a version may nest deeply.
        let mut stack: Vec<&Node> = index.children("").iter().rev().copied().collect();
        while let Some(n) = stack.pop() {
            index.order.push(n);
            stack.extend(index.children(&n.path).iter().rev());
        }
        index.at = index
            .order
            .iter()
            .enumerate()
            .map(|(i, n)| (n.path.as_str(), i))
            .collect();
        index
    }

    /// The visible children of `parent`, by order, then path.
    #[must_use]
    pub fn children(&self, parent: &str) -> &[&'a Node] {
        self.kids.get(parent).map_or(&[], Vec::as_slice)
    }

    /// Reading order: the sidebar's pages, depth first. The root is not in it.
    #[must_use]
    pub fn reading_order(&self) -> &[&'a Node] {
        &self.order
    }

    /// `{"prev": .., "next": ..}` for `path` (each a link or null); both null for a page not in reading order.
    #[must_use]
    pub fn pager(&self, path: &str) -> Value {
        let Some(&i) = self.at.get(path) else {
            return json!({ "prev": null, "next": null });
        };
        let order = &self.order;
        let prev = i.checked_sub(1).and_then(|p| order.get(p)).map(|n| link(n));
        let next = if order[i].cards {
            // Its subtree follows it in reading order: skip past it.
            order.iter().skip(i + 1).find(|n| !is_below(&n.path, path))
        } else {
            order.get(i + 1)
        };
        json!({ "prev": prev, "next": next.map(|n| link(n)) })
    }

    /// Links from the root down to (not including) `path`.
    #[must_use]
    pub fn breadcrumbs(&self, path: &str) -> Vec<Value> {
        let by_path = |p: &str| self.by_path.get(p).copied();
        let mut out = Vec::new();
        let mut at = by_path(path).and_then(|n| n.parent.as_deref());
        while let Some(n) = at.and_then(by_path) {
            out.push(link(n));
            at = n.parent.as_deref();
        }
        out.reverse();
        out
    }
}

fn is_below(path: &str, ancestor: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn link(n: &Node) -> Value {
    json!({ "path": n.path, "title": n.title, "url": n.url })
}

#[cfg(test)]
mod tests {
    use super::{Index, Node};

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
        let paths: Vec<&str> = Index::new(&t)
            .reading_order()
            .iter()
            .map(|n| n.path.as_str())
            .collect();
        assert_eq!(paths, ["a", "a/x", "b", "c"]);
    }

    #[test]
    fn a_cards_page_skips_its_subtree_for_next() {
        let t = tree();
        let index = Index::new(&t);
        let p = index.pager("a");
        assert_eq!(p["prev"], serde_json::Value::Null);
        assert_eq!(p["next"]["path"], "b");
        let p = index.pager("a/x");
        assert_eq!(
            (p["prev"]["path"].as_str(), p["next"]["path"].as_str()),
            (Some("a"), Some("b"))
        );
        assert_eq!(index.pager("a/h")["next"], serde_json::Value::Null);
    }

    #[test]
    fn breadcrumbs_run_from_the_root() {
        let t = tree();
        let index = Index::new(&t);
        let crumbs: Vec<String> = index
            .breadcrumbs("a/x")
            .iter()
            .map(|c| c["url"].as_str().unwrap_or("").to_owned())
            .collect();
        assert_eq!(crumbs, ["/d/", "/d/a"]);
        assert!(index.breadcrumbs("").is_empty());
    }
}
