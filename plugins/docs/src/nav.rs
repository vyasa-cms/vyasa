//! The documentation sections' markup: sidebar, table of contents,
//! pager, breadcrumbs, version banner and search box.
//!
//! The host hands a section everything it may use in the payload's
//! `context` (the entry, the whole published tree of its type, the page's
//! headings); these functions only turn that into HTML. Nothing here
//! queries anything, so every output is a pure function of the payload and
//! caches with the page.

use std::collections::HashMap;

use serde_json::Value;

use crate::blocks::esc;

/// One node of the published tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Entry id (a string: snowflakes do not survive JSON numbers).
    pub id: String,
    /// Parent id, `None` at the top.
    pub parent: Option<String>,
    /// Order among siblings.
    pub position: i64,
    /// Title.
    pub title: String,
    /// URL segment.
    pub slug: String,
    /// Public path.
    pub url: String,
    /// Field `hide_from_nav`.
    pub hide: bool,
    /// Field `version_root`.
    pub version_root: bool,
    /// Field `section_root`.
    pub section_root: bool,
    /// Field `section_label`.
    pub label: String,
    /// Field `cards`: the page is a generated list of its children.
    pub cards: bool,
}

/// One heading of the current page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toc {
    /// 2..=6.
    pub level: u8,
    /// `#vy-h-3`.
    pub anchor: String,
    /// Plain text.
    pub text: String,
}

/// The page a section is rendering for.
#[derive(Debug, Clone, Default)]
pub struct Page {
    /// The current entry's id.
    pub id: String,
    /// Ids from the top of the tree down to (not including) the entry.
    pub ancestors: Vec<String>,
    /// The published tree of the entry's type.
    pub tree: Vec<Node>,
    /// The page's headings.
    pub toc: Vec<Toc>,
    /// Position in `tree` by id: built once by [`parse`], so a lookup is not a walk of the tree.
    by_id: HashMap<String, usize>,
    /// Positions in `tree` of each parent's children, in sibling order.
    kids: HashMap<Option<String>, Vec<usize>>,
}

fn node_of(v: &Value) -> Option<Node> {
    let f = &v["fields"];
    Some(Node {
        id: v["id"].as_str()?.to_owned(),
        parent: v["parent_id"].as_str().map(str::to_owned),
        position: v["position"].as_i64().unwrap_or(0),
        title: v["title"].as_str().unwrap_or("").to_owned(),
        slug: v["slug"].as_str().unwrap_or("").to_owned(),
        url: v["url"].as_str()?.to_owned(),
        hide: f["hide_from_nav"].as_bool().unwrap_or(false),
        version_root: f["version_root"].as_bool().unwrap_or(false),
        section_root: f["section_root"].as_bool().unwrap_or(false),
        label: f["section_label"].as_str().unwrap_or("").to_owned(),
        cards: f["cards"].as_bool().unwrap_or(false),
    })
}

/// A `render-section` payload as the host sends it, read without building a
/// JSON tree: strings are borrowed where they need no unescaping, and every
/// key a section does not use (the bound entries, other fields) is skipped.
#[derive(serde::Deserialize)]
pub struct Payload<'a> {
    /// Section kind.
    #[serde(borrow)]
    pub kind: Option<std::borrow::Cow<'a, str>>,
    /// The studio previewing a template.
    #[serde(default)]
    pub editor: bool,
    /// The section instance's settings, kept raw.
    #[serde(borrow, default)]
    pub settings: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow, default)]
    context: Option<RawContext<'a>>,
}

#[derive(serde::Deserialize)]
struct RawContext<'a> {
    #[serde(borrow, default)]
    entry: Option<RawNode<'a>>,
    #[serde(borrow, default)]
    tree: Vec<RawNode<'a>>,
    #[serde(borrow, default)]
    toc: Vec<RawToc<'a>>,
}

type Text<'a> = std::borrow::Cow<'a, str>;

#[derive(serde::Deserialize)]
struct RawNode<'a> {
    #[serde(borrow, default)]
    id: Option<Text<'a>>,
    #[serde(borrow, default)]
    parent_id: Option<Text<'a>>,
    #[serde(default)]
    position: Option<i64>,
    #[serde(borrow, default)]
    title: Option<Text<'a>>,
    #[serde(borrow, default)]
    slug: Option<Text<'a>>,
    #[serde(borrow, default)]
    url: Option<Text<'a>>,
    #[serde(borrow, default)]
    ancestors: Option<Vec<Text<'a>>>,
    #[serde(borrow, default)]
    fields: Option<RawFields<'a>>,
}

/// A node's fields. Each is read leniently, like the `Value` reads this
/// replaced: a field of another type (a legacy or hand-imported row) counts
/// as absent instead of failing the whole payload, and with it every docs
/// section on the page.
#[derive(serde::Deserialize, Default)]
struct RawFields<'a> {
    #[serde(default, deserialize_with = "lenient_bool")]
    hide_from_nav: Option<bool>,
    #[serde(default, deserialize_with = "lenient_bool")]
    version_root: Option<bool>,
    #[serde(default, deserialize_with = "lenient_bool")]
    section_root: Option<bool>,
    #[serde(borrow, default, deserialize_with = "lenient_text")]
    section_label: Option<Text<'a>>,
    #[serde(default, deserialize_with = "lenient_bool")]
    cards: Option<bool>,
}

/// A bool, or `None` for any other JSON value.
fn lenient_bool<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum B {
        Bool(bool),
        Other(serde::de::IgnoredAny),
    }
    Ok(match <Option<B> as serde::Deserialize>::deserialize(d)? {
        Some(B::Bool(b)) => Some(b),
        Some(B::Other(_)) | None => None,
    })
}

/// A string, or `None` for any other JSON value.
fn lenient_text<'de: 'a, 'a, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Text<'a>>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum T<'a> {
        Text(#[serde(borrow)] Text<'a>),
        Other(serde::de::IgnoredAny),
    }
    Ok(
        match <Option<T<'a>> as serde::Deserialize>::deserialize(d)? {
            Some(T::Text(t)) => Some(t),
            Some(T::Other(_)) | None => None,
        },
    )
}

#[derive(serde::Deserialize)]
struct RawToc<'a> {
    level: Option<u64>,
    #[serde(borrow)]
    anchor: Option<Text<'a>>,
    #[serde(borrow)]
    text: Option<Text<'a>>,
}

impl RawNode<'_> {
    fn to_node(&self) -> Option<Node> {
        let f = self.fields.as_ref();
        Some(Node {
            id: self.id.as_deref()?.to_owned(),
            parent: self.parent_id.as_deref().map(str::to_owned),
            position: self.position.unwrap_or(0),
            title: self.title.as_deref().unwrap_or("").to_owned(),
            slug: self.slug.as_deref().unwrap_or("").to_owned(),
            url: self.url.as_deref()?.to_owned(),
            hide: f.and_then(|f| f.hide_from_nav).unwrap_or(false),
            version_root: f.and_then(|f| f.version_root).unwrap_or(false),
            section_root: f.and_then(|f| f.section_root).unwrap_or(false),
            label: f
                .and_then(|f| f.section_label.as_deref())
                .unwrap_or("")
                .to_owned(),
            cards: f.and_then(|f| f.cards).unwrap_or(false),
        })
    }
}

/// Reads the [`Page`] out of a payload read by [`Payload`].
///
/// Only the nodes a section can show are kept: the top level (versions and
/// sections for the switcher), the page's own ancestors, and everything
/// under the page's nav root (its version or doc section). A site with three
/// versions of a thousand pages each then indexes about a third of its tree
/// per call instead of all of it. `whole` keeps every node: the version
/// banner looks for the same page in the latest tree.
#[must_use]
pub fn page_of(payload: &Payload<'_>, whole: bool) -> Option<Page> {
    let ctx = payload.context.as_ref()?;
    let entry = ctx.entry.as_ref()?;
    let id = entry.id.as_deref()?;
    let ancestors: Vec<String> = entry
        .ancestors
        .as_ref()?
        .iter()
        .map(ToString::to_string)
        .collect();
    let raw = &ctx.tree;
    let by_id: HashMap<&str, usize> = raw
        .iter()
        .enumerate()
        .filter_map(|(i, n)| Some((n.id.as_deref()?, i)))
        .collect();
    let flag = |id: &str, f: fn(&RawFields<'_>) -> Option<bool>| {
        by_id
            .get(id)
            .and_then(|&i| raw[i].fields.as_ref())
            .and_then(f)
            .unwrap_or(false)
    };
    // The nav root, as `Page::version_root` / `section_root` find it.
    let top = ancestors.first().map_or(id, String::as_str);
    let root: Option<&str> = if flag(top, |f| f.version_root) {
        Some(top)
    } else {
        ancestors
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(id))
            .rfind(|a| flag(a, |f| f.section_root))
    };
    // The top-level ancestor of a node, or whether its chain passes `root`.
    let keep = |n: &RawNode<'_>| -> bool {
        let Some(nid) = n.id.as_deref() else {
            return false;
        };
        if whole || n.parent_id.is_none() || nid == id || ancestors.iter().any(|a| a == nid) {
            return true;
        }
        let mut cur = n.parent_id.as_deref();
        let mut last = nid;
        for _ in 0..64 {
            let Some(p) = cur else { break };
            if Some(p) == root {
                return true;
            }
            last = p;
            cur = by_id.get(p).and_then(|&i| raw[i].parent_id.as_deref());
        }
        // Without a nav root the sidebar lists the top-level pages that are
        // not versions or sections, and everything under them.
        root.is_none()
            && cur.is_none()
            && !flag(last, |f| f.version_root)
            && !flag(last, |f| f.section_root)
    };
    let mut tree: Vec<Node> = raw
        .iter()
        .filter(|n| keep(n))
        .filter_map(RawNode::to_node)
        .collect();
    // The tree is what the host could list; when it lacks the page itself
    // (a tree read that failed or was cut short), the page still knows its
    // own title, so its heading and trail do not vanish with it.
    if !tree.iter().any(|n| n.id == id) {
        tree.extend(entry.to_node());
    }
    let mut page = Page {
        id: id.to_owned(),
        ancestors,
        tree,
        toc: ctx
            .toc
            .iter()
            .filter_map(|t| {
                Some(Toc {
                    level: u8::try_from(t.level?).ok()?,
                    anchor: t.anchor.as_deref()?.to_owned(),
                    text: t.text.as_deref()?.to_owned(),
                })
            })
            .collect(),
        by_id: HashMap::new(),
        kids: HashMap::new(),
    };
    page.reindex();
    Some(page)
}

/// Reads a `render-section` payload's `context`.
#[must_use]
pub fn parse(payload: &Value) -> Option<Page> {
    let ctx = payload.get("context")?;
    let entry = ctx.get("entry")?;
    let mut tree: Vec<Node> = ctx["tree"]
        .as_array()
        .map(|a| a.iter().filter_map(node_of).collect())
        .unwrap_or_default();
    // The tree is what the host could list; when it lacks the page itself
    // (a tree read that failed or was cut short), the page still knows its
    // own title, so its heading and trail do not vanish with it.
    let id = entry["id"].as_str()?;
    if !tree.iter().any(|n| n.id == id) {
        tree.extend(node_of(entry));
    }
    let mut page = Page {
        id: id.to_owned(),
        ancestors: entry["ancestors"]
            .as_array()?
            .iter()
            .filter_map(|a| a.as_str().map(str::to_owned))
            .collect(),
        tree,
        toc: ctx["toc"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| {
                        Some(Toc {
                            level: u8::try_from(t["level"].as_u64()?).ok()?,
                            anchor: t["anchor"].as_str()?.to_owned(),
                            text: t["text"].as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        by_id: HashMap::new(),
        kids: HashMap::new(),
    };
    page.reindex();
    Some(page)
}

impl Page {
    /// Builds the id and children indexes. A tree of a thousand pages is read
    /// by every section of every page, so each lookup must be a map read:
    /// scanning the tree per node made the sidebar quadratic, and on a site
    /// with several versions it ran past the plugin's time limit.
    fn reindex(&mut self) {
        self.by_id.clear();
        self.kids.clear();
        for (i, n) in self.tree.iter().enumerate() {
            self.by_id.entry(n.id.clone()).or_insert(i);
            self.kids.entry(n.parent.clone()).or_default().push(i);
        }
        let tree = &self.tree;
        for v in self.kids.values_mut() {
            v.sort_by(|&a, &b| {
                tree[a]
                    .position
                    .cmp(&tree[b].position)
                    .then_with(|| tree[a].id.cmp(&tree[b].id))
            });
        }
    }

    fn node(&self, id: &str) -> Option<&Node> {
        self.by_id.get(id).map(|&i| &self.tree[i])
    }

    fn current(&self) -> Option<&Node> {
        self.node(&self.id)
    }

    /// Children of `parent` (`None` = top level), in order.
    fn children(&self, parent: Option<&str>) -> Vec<&Node> {
        self.kids
            .get(&parent.map(str::to_owned))
            .map(|v| v.iter().map(|&i| &self.tree[i]).collect())
            .unwrap_or_default()
    }

    /// The version entry this page lives under, if it is not in the latest tree.
    fn version_root(&self) -> Option<&Node> {
        let top = self
            .ancestors
            .first()
            .map(String::as_str)
            .or(Some(self.id.as_str()))?;
        self.node(top).filter(|n| n.version_root)
    }

    /// The doc section this page lives under, if any.
    fn section_root(&self) -> Option<&Node> {
        // The deepest section root on the way down: `engine/0.2` wins over its parent `engine`.
        self.ancestors
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(self.id.as_str()))
            .filter_map(|id| self.node(id))
            .rfind(|n| n.section_root)
    }

    /// Whether `n` hangs anywhere under `ancestor`.
    fn is_below(&self, n: &Node, ancestor: &str) -> bool {
        let mut cur = n.parent.as_deref();
        let mut hops = 0;
        while let Some(id) = cur {
            if id == ancestor {
                return true;
            }
            hops += 1;
            if hops > 64 {
                break;
            }
            cur = self.node(id).and_then(|p| p.parent.as_deref());
        }
        false
    }

    /// The nodes the sidebar lists at its top level.
    fn nav_roots(&self) -> Vec<&Node> {
        match self.version_root().or_else(|| self.section_root()) {
            Some(v) => self.children(Some(&v.id)),
            None => self
                .children(None)
                .into_iter()
                .filter(|n| !n.version_root && !n.section_root)
                .collect(),
        }
    }

    /// Visible pages in reading order within the current nav tree.
    fn flat(&self) -> Vec<&Node> {
        fn walk<'a>(p: &'a Page, nodes: Vec<&'a Node>, out: &mut Vec<&'a Node>) {
            for n in nodes {
                if n.hide || n.version_root || n.section_root {
                    continue;
                }
                out.push(n);
                walk(p, p.children(Some(&n.id)), out);
            }
        }
        let mut out = Vec::new();
        walk(self, self.nav_roots(), &mut out);
        out
    }

    fn base(&self) -> String {
        self.current()
            .and_then(|n| n.url.strip_prefix('/'))
            .and_then(|u| u.split('/').next())
            .map_or_else(|| "docs".to_owned(), str::to_owned)
    }
}

/// The sidebar: a collapsible tree with the current page marked, a version
/// switcher when the site has more than one version.
#[must_use]
pub fn sidebar(page: &Page, latest_label: &str, unreleased: &[String]) -> String {
    let mut out = String::from(
        "<details class=\"docs-drawer\" open><summary class=\"docs-drawer__toggle\">Pages</summary>",
    );
    out.push_str(&version_switcher(page, latest_label, unreleased));
    out.push_str("<nav class=\"docs-nav\" aria-label=\"Documentation\">");
    out.push_str(&list(page, page.nav_roots(), 0));
    out.push_str("</nav></details>");
    out
}

fn list(page: &Page, nodes: Vec<&Node>, depth: usize) -> String {
    let mut out = String::from("<ul class=\"docs-nav__list\">");
    let mut last_label = String::new();
    for n in nodes {
        if n.hide || n.version_root || n.section_root {
            continue;
        }
        if !n.label.is_empty() && n.label != last_label {
            out.push_str(&format!(
                "<li class=\"docs-nav__label\">{}</li>",
                esc(&n.label)
            ));
            last_label.clone_from(&n.label);
        }
        let kids = page.children(Some(&n.id));
        let is_current = n.id == page.id;
        let on_path = page.ancestors.contains(&n.id) || is_current;
        let link = format!(
            "<a class=\"docs-nav__link{}\" href=\"{}\"{}>{}</a>",
            if is_current { " is-current" } else { "" },
            esc(&n.url),
            if is_current {
                " aria-current=\"page\""
            } else {
                ""
            },
            esc(&n.title)
        );
        let visible_kids: Vec<&Node> = kids
            .iter()
            .copied()
            .filter(|k| !k.hide && !k.version_root && !k.section_root)
            .collect();
        if visible_kids.is_empty() {
            out.push_str(&format!("<li class=\"docs-nav__item\">{link}</li>"));
        } else {
            out.push_str(&format!(
                "<li class=\"docs-nav__item docs-nav__group\"><details{}><summary>{link}</summary>{}</details></li>",
                if on_path || depth == 0 { " open" } else { "" },
                list(page, kids, depth + 1)
            ));
        }
    }
    out.push_str("</ul>");
    out
}

fn version_switcher(page: &Page, latest_label: &str, unreleased: &[String]) -> String {
    if page.section_root().is_some() {
        return String::new();
    }
    let roots: Vec<&Node> = page
        .children(None)
        .into_iter()
        .filter(|n| n.version_root)
        .collect();
    if roots.is_empty() {
        return String::new();
    }
    let current_root = page.version_root().map(|n| n.id.as_str());
    let mut out = String::from(
        "<div class=\"docs-versions\"><span class=\"docs-versions__label\">Version</span><ul>",
    );
    out.push_str(&format!(
        "<li><a class=\"docs-versions__link{}\" href=\"/{}\">{}</a></li>",
        if current_root.is_none() {
            " is-current"
        } else {
            ""
        },
        esc(&page.base()),
        esc(latest_label)
    ));
    for r in roots {
        let mark = if unreleased.contains(&r.title) {
            " <span class=\"docs-versions__mark\">unreleased</span>"
        } else {
            ""
        };
        out.push_str(&format!(
            "<li><a class=\"docs-versions__link{}\" href=\"{}\">{}{mark}</a></li>",
            if current_root == Some(r.id.as_str()) {
                " is-current"
            } else {
                ""
            },
            esc(&r.url),
            esc(&r.title)
        ));
    }
    out.push_str("</ul></div>");
    out
}

/// "On this page": the h2 and h3 headings. Empty with fewer than two.
#[must_use]
pub fn toc(page: &Page) -> String {
    let items: Vec<&Toc> = page
        .toc
        .iter()
        .filter(|t| t.level == 2 || t.level == 3)
        .collect();
    if items.len() < 2 {
        return String::new();
    }
    let mut out = String::from("<details class=\"docs-toc__drawer\" open><summary class=\"docs-toc__toggle\">On this page</summary><nav class=\"docs-toc\" aria-label=\"On this page\"><ol>");
    for t in items {
        out.push_str(&format!(
            "<li class=\"docs-toc__l{}\"><a href=\"{}\">{}</a></li>",
            t.level,
            esc(&t.anchor),
            toc_text(&t.text)
        ));
    }
    out.push_str("</ol></nav></details>");
    out
}

/// A heading's text for the contents list: drops inline formatting tags
/// the importer leaves (`<em>`, `<strong>`, `<s>`, `<a ...>`), decodes
/// one layer of host-escaped HTML entities, escapes cleanly, and restores
/// literal `<code>…</code>` pairs.
fn toc_text(text: &str) -> String {
    let stripped = strip_inline_tags(text);
    let plain = |s: &str| esc(&decode_entities_once(s));
    let mut out = String::with_capacity(stripped.len());
    let mut rest = stripped.as_str();
    while let Some(open) = rest.find("<code>") {
        out.push_str(&plain(&rest[..open]));
        let after_open = &rest[open + "<code>".len()..];
        if let Some(close) = after_open.find("</code>") {
            out.push_str("<code>");
            out.push_str(&plain(&after_open[..close]));
            out.push_str("</code>");
            rest = &after_open[close + "</code>".len()..];
        } else {
            out.push_str("&lt;code&gt;");
            rest = after_open;
        }
    }
    out.push_str(&plain(rest));
    out
}

/// Drops inline formatting tags emitted by the docs importer (`em`,
/// `strong`, `s`, `a`) while preserving `<code>`, `</code>`, and plain `<`
/// text (including `<script>` so the caller escapes it).
fn strip_inline_tags(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if let Some(end) = match_inline_tag(text, i) {
                i = end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_inline_tag(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start + 1..];
    for exact in ["em>", "/em>", "strong>", "/strong>", "s>", "/s>", "/a>"] {
        if rest.starts_with(exact) {
            return Some(start + 1 + exact.len());
        }
    }
    let after_name = rest.strip_prefix('a')?;
    if !after_name.starts_with([' ', '>']) {
        return None;
    }
    let mut quote: Option<u8> = None;
    for (offset, b) in after_name.bytes().enumerate() {
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(start + 2 + offset + 1);
        }
    }
    None
}

/// Single-pass HTML entity decoder: decodes one entity layer and never
/// re-scans the decoded replacement (`&amp;lt;` becomes `&lt;`, not `<`).
pub(crate) fn decode_entities_once(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some((ch, end)) = decode_entity_at(&text[i..]) {
                out.push(ch);
                i += end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity_at(s: &str) -> Option<(char, usize)> {
    for (pat, ch) in [
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&quot;", '"'),
        ("&#39;", '\''),
        ("&#x27;", '\''),
        ("&#X27;", '\''),
    ] {
        if s.starts_with(pat) {
            return Some((ch, pat.len()));
        }
    }
    let rest = s.strip_prefix("&#")?;
    let semi = rest.as_bytes().iter().take(10).position(|&b| b == b';')?;
    let body = &rest[..semi];
    if body.is_empty() {
        return None;
    }
    let code = if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        if hex.is_empty() {
            return None;
        }
        u32::from_str_radix(hex, 16).ok()?
    } else {
        body.parse::<u32>().ok()?
    };
    if code == 0 {
        return None;
    }
    let ch = char::from_u32(code)?;
    Some((ch, 2 + semi + 1))
}

/// Previous and next page in reading order.
#[must_use]
pub fn pager(page: &Page) -> String {
    let flat = page.flat();
    let Some(i) = flat.iter().position(|n| n.id == page.id) else {
        return String::new();
    };
    let link = |n: &Node, rel: &str, word: &str| {
        format!("<a class=\"docs-pager__link docs-pager__{rel}\" rel=\"{rel}\" href=\"{}\"><span class=\"docs-pager__hint\">{word}</span><span class=\"docs-pager__title\">{}</span></a>", esc(&n.url), esc(&n.title))
    };
    let prev = i
        .checked_sub(1)
        .and_then(|p| flat.get(p))
        .map(|n| link(n, "prev", "Previous"));
    // A page that is only a list of its children (shown as cards) has them
    // one click away: Next starts at the page after its subtree.
    let after = if flat[i].cards {
        flat.iter()
            .skip(i + 1)
            .find(|n| !page.is_below(n, &flat[i].id))
    } else {
        flat.get(i + 1)
    };
    let next = after.map(|n| link(n, "next", "Next"));
    if prev.is_none() && next.is_none() {
        return String::new();
    }
    format!(
        "<nav class=\"docs-pager\" aria-label=\"Pager\">{}{}</nav>",
        prev.unwrap_or_default(),
        next.unwrap_or_default()
    )
}

/// Docs › Section › Page.
#[must_use]
pub fn breadcrumbs(page: &Page, home_label: &str) -> String {
    let Some(cur) = page.current() else {
        return String::new();
    };
    // A section (`Engine 0.2`) is the trail's first entry: its own title and
    // address replace the generic "Docs" and every group above it, so the
    // trail reads "Engine 0.2 › Concepts" and repeats nothing.
    let section = page.section_root();
    let (home_url, home_text) = match section {
        Some(sec) => (sec.url.clone(), sec.title.clone()),
        None => (format!("/{}", page.base()), home_label.to_owned()),
    };
    let mut out = format!(
        "<nav class=\"docs-crumbs\" aria-label=\"Breadcrumb\"><ol><li><a href=\"{}\">{}</a></li>",
        esc(&home_url),
        esc(&home_text)
    );
    let start = section
        .and_then(|sec| page.ancestors.iter().position(|id| *id == sec.id))
        .map_or(0, |i| i + 1);
    for id in page.ancestors.iter().skip(start) {
        if let Some(n) = page.node(id) {
            if n.version_root || n.section_root {
                continue;
            }
            out.push_str(&format!(
                "<li><a href=\"{}\">{}</a></li>",
                esc(&n.url),
                esc(&n.title)
            ));
        }
    }
    out.push_str(&format!(
        "<li aria-current=\"page\">{}</li></ol></nav>",
        esc(&cur.title)
    ));
    // The page's own `# Heading` became its title and left the body, so
    // the heading is drawn here, under the trail that leads to it.
    out.push_str(&format!(
        "<h1 class=\"docs-title\">{}</h1>",
        esc(&cur.title)
    ));
    out
}

/// The notice on a page of an old version, linking to the same page in the latest.
#[must_use]
pub fn banner(page: &Page, latest_label: &str, unreleased: &[String]) -> String {
    let Some(root) = page.version_root() else {
        return String::new();
    };
    // The same page in the latest tree: follow the slugs below the version.
    let mut target: Option<&Node> = None;
    let mut parent: Option<&str> = None;
    let chain: Vec<&Node> = page
        .ancestors
        .iter()
        .skip(1)
        .filter_map(|id| page.node(id))
        .chain(page.current())
        .collect();
    for step in chain {
        let found = page
            .children(parent)
            .into_iter()
            .find(|n| n.slug == step.slug && !n.version_root);
        match found {
            Some(n) => {
                target = Some(n);
                parent = Some(&n.id);
            }
            None => {
                target = None;
                break;
            }
        }
    }
    let href = target.map_or_else(|| format!("/{}", page.base()), |n| n.url.clone());
    let kind = if unreleased.contains(&root.title) {
        "the unreleased documentation for"
    } else {
        "the documentation for"
    };
    format!(
        "<div class=\"docs-banner\" role=\"note\"><span>You are reading {kind} <strong>{}</strong>.</span> <a href=\"{}\">Go to {}</a></div>",
        esc(&root.title),
        esc(&href),
        esc(latest_label)
    )
}

/// The search box: a GET form to `/<base>/search`, which the site turns
/// into its scoped search (`/search?type=doc&term=doc-version:v2`).
#[must_use]
pub fn search(page: &Page, latest_version: &str, placeholder: &str) -> String {
    if let Some(sec) = page.section_root() {
        return search_form(
            page,
            &format!(
                "doc-section:{}",
                crate::plan::slugify(sec.url.trim_start_matches("/docs/")).replace('/', "-")
            ),
            placeholder,
        );
    }
    let version = page.version_root().map_or_else(
        || crate::plan::slugify(latest_version),
        |n| crate::plan::slugify(&n.slug),
    );
    let term = if version.is_empty() {
        String::new()
    } else {
        format!("doc-version:{version}")
    };
    search_form(page, &term, placeholder)
}

fn search_form(page: &Page, term: &str, placeholder: &str) -> String {
    let hidden = if term.is_empty() {
        String::new()
    } else {
        format!(
            "<input type=\"hidden\" name=\"term\" value=\"{}\">",
            esc(term)
        )
    };
    format!(
        "<form class=\"docs-search\" role=\"search\" action=\"/{}/search\" method=\"get\"><input class=\"docs-search__input\" type=\"search\" name=\"q\" placeholder=\"{}\" aria-label=\"{}\" autocomplete=\"off\">{hidden}<button class=\"docs-search__button\" type=\"submit\">Search</button></form>",
        esc(&page.base()),
        esc(placeholder),
        esc(placeholder)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A field of the wrong type counts as absent, as the old `Value` read had it, and does not fail
    /// the payload (and with it every docs section on the page).
    #[test]
    fn a_field_of_another_type_reads_as_absent() {
        let f: RawFields<'_> = serde_json::from_str(
            r#"{"hide_from_nav": "yes", "version_root": 1, "section_root": null, "section_label": 3, "cards": [true]}"#,
        )
        .unwrap();
        assert_eq!(
            (f.hide_from_nav, f.version_root, f.section_root, f.cards),
            (None, None, None, None)
        );
        assert!(f.section_label.is_none());
        let f: RawFields<'_> = serde_json::from_str(
            r#"{"hide_from_nav": true, "version_root": false, "section_label": "Guides", "cards": true}"#,
        )
        .unwrap();
        assert_eq!(
            (f.hide_from_nav, f.version_root, f.section_root, f.cards),
            (Some(true), Some(false), None, Some(true))
        );
        assert_eq!(f.section_label.as_deref(), Some("Guides"));
    }

    /// Three versions of about a thousand pages each (staging's shape): every section of a deep page,
    /// from the payload the host sends, must render in well under the plugin's 2 s limit even unoptimised.
    #[test]
    fn a_site_of_three_thousand_pages_renders_every_section_quickly() {
        let mut tree = Vec::new();
        for v in 0..3 {
            let vid = format!("v{v}");
            tree.push(json!({"id": vid, "parent_id": null, "position": v, "title": format!("0.{v}"), "slug": format!("0-{v}"), "url": format!("/docs/0-{v}"), "fields": {"version_root": true}}));
            for g in 0..20 {
                let gid = format!("v{v}g{g}");
                tree.push(json!({"id": gid, "parent_id": vid, "position": g, "title": format!("Group {g}"), "slug": format!("g{g}"), "url": format!("/docs/0-{v}/g{g}"), "fields": {}}));
                for p in 0..49 {
                    tree.push(json!({"id": format!("{gid}p{p}"), "parent_id": gid, "position": p, "title": format!("Page {p}"), "slug": format!("p{p}"), "url": format!("/docs/0-{v}/g{g}/p{p}"), "fields": {}}));
                }
            }
        }
        assert!(tree.len() > 2900);
        let start = std::time::Instant::now();
        for kind in [
            "docs/sidebar",
            "docs/toc",
            "docs/pager",
            "docs/breadcrumbs",
            "docs/search",
            "docs/version-banner",
        ] {
            let payload = json!({"kind": kind, "settings": {}, "bound": [], "editor": false, "context": {
                "entry": {"id": "v2g19p48", "ancestors": ["v2", "v2g19"]},
                "toc": [], "tree": tree}});
            let payload = payload.to_string();
            let (out, peak) = crate::memtest::peak_during(|| {
                crate::sections::render(&payload, &crate::settings::Settings::default())
            });
            // The payload itself (about 1 MB here) is copied into the guest
            // before the call; a render may hold an eighth of the 64 MiB.
            assert!(
                peak < crate::memtest::GUEST_MEMORY / 8,
                "{kind} held {} KiB at once for a {} KiB payload",
                peak / 1024,
                payload.len() / 1024
            );
            eprintln!(
                "{kind}: peak {} KiB, payload {} KiB",
                peak / 1024,
                payload.len() / 1024
            );
            if kind == "docs/sidebar" {
                assert!(out.contains("docs-nav") && out.contains("aria-current"));
            }
        }
        assert!(
            start.elapsed() < std::time::Duration::from_millis(4000),
            "took {:?}",
            start.elapsed()
        );
        eprintln!(
            "six sections over {} pages: {:?}",
            tree.len(),
            start.elapsed()
        );
    }

    /// The typed read keeps only the page's version (plus the top level and
    /// its ancestors), and must render exactly what the whole tree renders.
    #[test]
    fn the_typed_read_renders_what_the_whole_tree_renders() {
        let mut tree = Vec::new();
        // The latest tree at the top level, then two versions and a doc section.
        for g in 0..3 {
            tree.push(json!({"id": format!("g{g}"), "parent_id": null, "position": g, "title": format!("Group {g}"), "slug": format!("g{g}"), "url": format!("/docs/g{g}"), "fields": {"section_label": if g == 1 { "Guides" } else { "" }}}));
            for p in 0..3 {
                tree.push(json!({"id": format!("g{g}p{p}"), "parent_id": format!("g{g}"), "position": p, "title": format!("Page {p}"), "slug": format!("p{p}"), "url": format!("/docs/g{g}/p{p}"), "fields": {"hide_from_nav": p == 2 && g == 0}}));
            }
        }
        for v in 0..2 {
            let vid = format!("v{v}");
            tree.push(json!({"id": vid, "parent_id": null, "position": 10 + v, "title": format!("0.{v}"), "slug": format!("0-{v}"), "url": format!("/docs/0-{v}"), "fields": {"version_root": true}}));
            for g in 0..3 {
                let gid = format!("v{v}g{g}");
                tree.push(json!({"id": gid, "parent_id": vid, "position": g, "title": format!("Group {g}"), "slug": format!("g{g}"), "url": format!("/docs/0-{v}/g{g}"), "fields": {}}));
                for p in 0..3 {
                    tree.push(json!({"id": format!("{gid}p{p}"), "parent_id": gid, "position": p, "title": format!("Page {p}"), "slug": format!("p{p}"), "url": format!("/docs/0-{v}/g{g}/p{p}"), "fields": {}}));
                }
            }
        }
        tree.push(json!({"id": "s", "parent_id": null, "position": 20, "title": "Platform", "slug": "platform", "url": "/docs/platform", "fields": {"section_root": true}}));
        tree.push(json!({"id": "s1", "parent_id": "s", "position": 0, "title": "Start", "slug": "start", "url": "/docs/platform/start", "fields": {"cards": true}}));
        tree.push(json!({"id": "s1a", "parent_id": "s1", "position": 0, "title": "A & \"b\"", "slug": "a", "url": "/docs/platform/start/a", "fields": {}}));
        let s = crate::settings::Settings::default();
        let old = |kind: &str, page: &Page| -> String {
            match kind {
                "docs/sidebar" => sidebar(page, &s.latest_label, &s.unreleased()),
                "docs/toc" => toc(page),
                "docs/pager" => pager(page),
                "docs/breadcrumbs" => breadcrumbs(page, &s.docs_title),
                "docs/version-banner" => banner(page, &s.latest_label, &s.unreleased()),
                _ => search(page, &s.latest_version, &s.search_placeholder),
            }
        };
        let toc = json!([{"level": 2, "anchor": "#vy-h-1", "text": "A"}, {"level": 2, "anchor": "#vy-h-2", "text": "B"}]);
        for (id, ancestors) in [
            ("v1g1p1", vec!["v1", "v1g1"]),
            ("v0g2p0", vec!["v0", "v0g2"]),
            ("g1p0", vec!["g1"]),
            ("g0", vec![]),
            ("s1a", vec!["s", "s1"]),
            ("v1", vec![]),
        ] {
            for kind in [
                "docs/sidebar",
                "docs/toc",
                "docs/pager",
                "docs/breadcrumbs",
                "docs/search",
                "docs/version-banner",
            ] {
                let payload = json!({"kind": kind, "settings": {}, "bound": [], "editor": false, "context": {
                    "entry": {"id": id, "ancestors": ancestors}, "toc": toc, "tree": tree}});
                let want = old(kind, &parse(&payload).unwrap());
                let got = crate::sections::render(&payload.to_string(), &s);
                assert_eq!(got, want, "{kind} on {id}");
            }
        }
    }

    fn n(id: &str, parent: Option<&str>, pos: i64, title: &str, url: &str, fields: Value) -> Value {
        json!({"id": id, "parent_id": parent, "position": pos, "title": title, "slug": url.rsplit('/').next().unwrap(), "url": url, "fields": fields})
    }

    fn payload(current: &str, ancestors: &[&str]) -> Value {
        json!({"kind": "docs/sidebar", "context": {
            "entry": {"id": current, "ancestors": ancestors},
            "toc": [{"level":2,"anchor":"#vy-h-1","text":"Intro"},{"level":3,"anchor":"#vy-h-2","text":"Deep"},{"level":2,"anchor":"#vy-h-3","text":"More <b>"}],
            "tree": [
                n("1", None, 10, "Overview", "/docs/overview", json!({})),
                n("2", None, 20, "Guides", "/docs/guides", json!({"section_label": "Learn"})),
                n("3", Some("2"), 10, "Install", "/docs/guides/install", json!({})),
                n("4", Some("2"), 20, "Secret", "/docs/guides/secret", json!({"hide_from_nav": true})),
                n("5", Some("2"), 30, "Deploy", "/docs/guides/deploy", json!({})),
                n("9", None, 900, "v1", "/docs/v1", json!({"version_root": true, "hide_from_nav": true})),
                n("10", Some("9"), 10, "Old install", "/docs/v1/install", json!({})),
                n("11", Some("9"), 20, "Old guide", "/docs/v1/guide", json!({})),
            ]
        }})
    }

    #[test]
    fn a_section_has_its_own_sidebar_breadcrumb_and_search_scope() {
        let v = json!({"context": {
            "entry": {"id": "22", "ancestors": ["20"]},
            "tree": [
                n("1", None, 10, "Overview", "/docs/overview", json!({})),
                n("9", None, 900, "v1", "/docs/v1", json!({"version_root": true, "hide_from_nav": true})),
                n("20", None, 950, "SQL reference", "/docs/sql", json!({"section_root": true, "hide_from_nav": true})),
                n("22", Some("20"), 10, "SELECT", "/docs/sql/select", json!({})),
                n("23", Some("20"), 20, "INSERT", "/docs/sql/insert", json!({})),
            ]
        }});
        let p = parse(&v).unwrap();
        let side = sidebar(&p, "latest", &[]);
        assert!(side.contains("SELECT") && side.contains("INSERT"));
        assert!(!side.contains("Overview") && !side.contains("docs-versions"));
        let crumbs = breadcrumbs(&p, "Docs");
        assert!(crumbs.contains("<a href=\"/docs/sql\">SQL reference</a>"));
        assert!(search(&p, "latest", "s").contains("value=\"doc-section:sql\""));
        assert!(pager(&p).contains("INSERT"));
        // The main sidebar never lists a section.
        let main = parse(&json!({"context": {"entry": {"id": "1", "ancestors": []}, "tree": v["context"]["tree"]}})).unwrap();
        let side = sidebar(&main, "latest", &[]);
        assert!(
            side.contains("Overview")
                && !side.contains("SQL reference")
                && !side.contains("SELECT")
        );
    }

    #[test]
    fn the_payload_parses() {
        let p = parse(&payload("3", &["2"])).unwrap();
        assert_eq!(p.id, "3");
        assert_eq!(p.tree.len(), 8);
        assert_eq!(p.toc.len(), 3);
        assert!(p.node("9").unwrap().version_root);
        assert!(parse(&json!({"kind": "x"})).is_none());
    }

    #[test]
    fn the_sidebar_marks_the_current_page_opens_its_path_and_hides_hidden_pages() {
        let p = parse(&payload("3", &["2"])).unwrap();
        let html = sidebar(&p, "Latest", &[]);
        assert!(html.contains("aria-current=\"page\""), "{html}");
        assert_eq!(html.matches("aria-current").count(), 1);
        assert!(
            html.contains("<li class=\"docs-nav__label\">Learn</li>"),
            "{html}"
        );
        assert!(!html.contains("Secret"), "hidden page leaked into nav");
        assert!(
            !html.contains("Old install"),
            "old version leaked into latest nav"
        );
        assert!(html.contains("<details open><summary><a class=\"docs-nav__link\" href=\"/docs/guides\">Guides</a>"), "{html}");
        assert!(html.contains("docs-versions"), "{html}");
        assert!(html.contains("href=\"/docs/v1\""));
    }

    #[test]
    fn inside_an_old_version_the_nav_is_that_versions_pages() {
        let p = parse(&payload("10", &["9"])).unwrap();
        let html = sidebar(&p, "Latest", &[]);
        assert!(html.contains("Old guide") && html.contains("Old install"));
        assert!(!html.contains("Overview"));
    }

    #[test]
    fn the_toc_lists_h2_and_h3_escaped_and_is_empty_for_short_pages() {
        let p = parse(&payload("3", &["2"])).unwrap();
        let html = toc(&p);
        assert!(html.contains("docs-toc__l3"));
        assert!(html.contains("More &lt;b&gt;"), "{html}");
        let mut short = p.clone();
        short.toc.truncate(1);
        assert_eq!(toc(&short), "");
    }

    #[test]
    fn the_pager_walks_visible_pages_in_reading_order() {
        let p = parse(&payload("3", &["2"])).unwrap();
        let html = pager(&p);
        assert!(
            html.contains("href=\"/docs/guides\""),
            "prev of install is its folder: {html}"
        );
        assert!(
            html.contains("href=\"/docs/guides/deploy\""),
            "next skips the hidden page: {html}"
        );
        let first = parse(&payload("1", &[])).unwrap();
        assert!(!pager(&first).contains("rel=\"prev\""));
    }

    #[test]
    fn a_cards_page_pages_on_to_the_page_after_its_children() {
        // Guides is only a list of Install and Deploy: Next must not be Install.
        let mut v = payload("2", &[]);
        v["context"]["tree"][1]["fields"]["cards"] = json!(true);
        let html = pager(&parse(&v).unwrap());
        assert!(!html.contains("/docs/guides/install"), "{html}");
        assert!(
            !html.contains("rel=\"next\""),
            "Guides is the last top page: {html}"
        );
        // A page that has its own text keeps its children as Next.
        let plain = pager(&parse(&payload("2", &[])).unwrap());
        assert!(plain.contains("href=\"/docs/guides/install\""), "{plain}");
        // The first child still goes back to the cards page.
        let mut v = payload("3", &["2"]);
        v["context"]["tree"][1]["fields"]["cards"] = json!(true);
        assert!(pager(&parse(&v).unwrap()).contains("href=\"/docs/guides\""));
    }

    #[test]
    fn a_page_missing_from_the_tree_still_gets_its_heading() {
        let mut v = payload("3", &["2"]);
        v["context"]["entry"]["title"] = json!("Lonely");
        v["context"]["entry"]["url"] = json!("/docs/lonely");
        v["context"]["tree"] = json!([]);
        let html = breadcrumbs(&parse(&v).unwrap(), "Docs");
        assert!(
            html.ends_with("<h1 class=\"docs-title\">Lonely</h1>"),
            "{html}"
        );
    }

    #[test]
    fn breadcrumbs_skip_the_version_entry() {
        let p = parse(&payload("10", &["9"])).unwrap();
        let html = breadcrumbs(&p, "Docs");
        assert!(html.contains("<a href=\"/docs\">Docs</a>"));
        assert!(!html.contains(">v1<"));
        assert!(html.contains("aria-current=\"page\">Old install"));
        assert!(html.ends_with("<h1 class=\"docs-title\">Old install</h1>"));
    }

    #[test]
    fn a_section_page_starts_its_trail_at_the_section_and_repeats_nothing() {
        let mut v = payload("10", &["9"]);
        for node in v["context"]["tree"].as_array_mut().unwrap() {
            if node["id"] == "9" {
                node["fields"]["section_root"] = json!(true);
                node["title"] = json!("Engine 0.2");
            }
        }
        let html = breadcrumbs(&parse(&v).unwrap(), "Docs");
        assert!(!html.contains(">Docs<"), "{html}");
        assert_eq!(html.matches("Engine 0.2").count(), 1, "{html}");
    }

    #[test]
    fn a_literal_code_pair_in_a_heading_is_drawn_as_code_in_the_contents() {
        assert_eq!(
            toc_text("<code>agg</code> and <b>x</b>"),
            "<code>agg</code> and &lt;b&gt;x&lt;/b&gt;"
        );
    }

    #[test]
    fn toc_text_decodes_host_entities_once_strips_inline_tags_and_escapes_unsafe_tags() {
        assert_eq!(
            toc_text("<code>remote(&quot;local&quot;)</code> is not supported"),
            "<code>remote(&quot;local&quot;)</code> is not supported"
        );
        assert_eq!(
            toc_text("<code>&lt;name&gt;</code>"),
            "<code>&lt;name&gt;</code>"
        );
        assert_eq!(toc_text("a &amp;lt; b"), "a &amp;lt; b");
        assert_eq!(toc_text("a < b & c"), "a &lt; b &amp; c");
        assert_eq!(toc_text("<em>x</em> y"), "x y");
        assert_eq!(
            toc_text("<strong>bold</strong> <a href=\"https://x.dev\">link</a> <s>old</s>"),
            "bold link old"
        );
        assert_eq!(
            toc_text("&#65; &#x42; &quot;hi&quot;"),
            "A B &quot;hi&quot;"
        );
        assert_eq!(
            toc_text("<script>alert(1)</script>"),
            "&lt;script&gt;alert(1)&lt;/script&gt;"
        );
        assert_eq!(
            toc_text("The <code>&lt;code&gt;</code> element"),
            "The <code>&lt;code&gt;</code> element"
        );
        assert_eq!(
            toc_text("Using &lt;code&gt; in text"),
            "Using &lt;code&gt; in text"
        );
        assert_eq!(
            toc_text("<code>&lt;/code&gt;</code>"),
            "<code>&lt;/code&gt;</code>"
        );
        assert_eq!(toc_text("<code>x"), "&lt;code&gt;x");
    }

    #[test]
    fn the_banner_appears_only_on_old_versions_and_links_to_the_same_page() {
        assert_eq!(
            banner(&parse(&payload("3", &["2"])).unwrap(), "latest", &[]),
            ""
        );
        let mut v = payload("10", &["9"]);
        // Give the latest tree an "install" at the top so the slug chain matches.
        v["context"]["tree"].as_array_mut().unwrap().push(n(
            "12",
            None,
            30,
            "Install",
            "/docs/install",
            json!({}),
        ));
        let html = banner(&parse(&v).unwrap(), "latest", &[]);
        assert!(html.contains("<strong>v1</strong>"), "{html}");
        assert!(html.contains("href=\"/docs/install\""), "{html}");
        let html = banner(&parse(&payload("11", &["9"])).unwrap(), "latest", &[]);
        assert!(
            html.contains("href=\"/docs\""),
            "no equivalent page: fall back to the docs home: {html}"
        );
    }

    #[test]
    fn an_unreleased_version_is_marked_in_the_switcher_and_the_banner() {
        let p = parse(&payload("10", &["9"])).unwrap();
        let un = vec!["v1".to_owned()];
        let html = sidebar(&p, "Latest", &un);
        assert!(html.contains("docs-versions__mark\">unreleased<"), "{html}");
        assert!(!sidebar(&p, "Latest", &[]).contains("unreleased"));
        assert!(banner(&p, "latest", &un).contains("the unreleased documentation for <strong>v1"));
        assert!(!banner(&p, "latest", &[]).contains("unreleased"));
    }

    #[test]
    fn search_carries_the_version_and_escapes() {
        let p = parse(&payload("3", &["2"])).unwrap();
        let html = search(&p, "v2", "Search \"docs\"");
        assert!(html.contains("action=\"/docs/search\""));
        assert!(html.contains("name=\"term\" value=\"doc-version:v2\""));
        assert!(html.contains("&quot;docs&quot;"));
        let old = parse(&payload("10", &["9"])).unwrap();
        assert!(search(&old, "v2", "s").contains("value=\"doc-version:v1\""));
    }
}
