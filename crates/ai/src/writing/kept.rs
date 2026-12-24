//! What a span of blocks holds that an edit must not lose: links, media,
//! embeds, quote sources, forms, patterns, plugin blocks and code.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;
use vyasa_core::block::{Block, BlockKind};

/// Attributes holding inline rich text.
const INLINE: &[&str] = &["text", "caption", "title", "label", "citation", "summary"];

/// One thing an edit must keep.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kept {
    Link(String),
    Medium(String),
    Embed(String),
    Source(String),
    Form(String),
    Pattern(String),
    Plugin(String),
    Code(String),
}

impl Kept {
    /// The web address, for the things that have one.
    pub(super) fn address(&self) -> Option<&str> {
        match self {
            Self::Link(a) | Self::Medium(a) | Self::Embed(a) | Self::Source(a) => Some(a),
            Self::Form(_) | Self::Pattern(_) | Self::Plugin(_) | Self::Code(_) => None,
        }
    }
}

impl fmt::Display for Kept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Link(a) => write!(f, "the link to {a}"),
            Self::Medium(a) => write!(f, "the media file {a}"),
            Self::Embed(a) => write!(f, "the embed of {a}"),
            Self::Source(a) => write!(f, "the quote source {a}"),
            Self::Form(s) => write!(f, "the form \"{s}\""),
            Self::Pattern(id) => write!(f, "the pattern {id}"),
            Self::Plugin(b) => write!(f, "the plugin block {}", head(b)),
            Self::Code(c) => write!(f, "the code block `{}`", head(c)),
        }
    }
}

fn head(s: &str) -> String {
    let mut out: String = s.chars().take(60).collect();
    if out.len() < s.len() {
        out.push('…');
    }
    out
}

/// Counts of everything to keep.
pub(super) type Inventory = BTreeMap<Kept, usize>;

/// Everything to keep in `blocks` and their children.
pub(super) fn inventory(blocks: &[Block]) -> Inventory {
    let mut out = Inventory::new();
    walk(blocks, &mut out);
    out
}

fn add(out: &mut Inventory, item: Kept) {
    *out.entry(item).or_insert(0) += 1;
}

fn walk(blocks: &[Block], out: &mut Inventory) {
    for block in blocks {
        if block.kind == BlockKind::Plugin {
            // Its attributes are the plugin's own, so it is kept whole.
            if let Ok(whole) = serde_json::to_string(block) {
                add(out, Kept::Plugin(whole));
            }
            continue;
        }
        attrs(block.kind, &block.attrs, out);
        walk(&block.children, out);
    }
}

fn attrs(kind: BlockKind, attrs: &Value, out: &mut Inventory) {
    let text = |name: &str| {
        attrs
            .get(name)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    if let Some(url) = text("url") {
        add(
            out,
            if kind == BlockKind::Embed {
                Kept::Embed(url.to_owned())
            } else {
                Kept::Medium(url.to_owned())
            },
        );
    }
    if let Some(id) = attrs.get("mediaId").and_then(Value::as_u64) {
        add(out, Kept::Medium(format!("/api/v1/media/{id}/raw")));
    }
    if let Some(href) = text("href") {
        add(out, Kept::Link(href.to_owned()));
    }
    if let Some(cite) = text("cite") {
        add(out, Kept::Source(cite.to_owned()));
    }
    if let Some(slug) = text("form_slug") {
        add(out, Kept::Form(slug.to_owned()));
    }
    if let Some(id) = attrs.get("pattern_id").filter(|v| !v.is_null()) {
        let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
        add(out, Kept::Pattern(id));
    }
    if kind == BlockKind::Code {
        if let Some(code) = text("code") {
            add(out, Kept::Code(code.to_owned()));
        }
    }
    for item in attrs
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(url) = item.get("url").and_then(Value::as_str) {
            add(out, Kept::Medium(url.to_owned()));
        }
    }
    for name in INLINE {
        if let Some(html) = text(name) {
            markup(html, false, out);
        }
    }
    for name in ["header", "rows"] {
        if let Some(cells) = attrs.get(name) {
            each_string(cells, &mut |html| markup(html, false, out));
        }
    }
    if let Some(html) = text("html") {
        markup(html, true, out);
    }
}

/// Calls `f` for every string inside `value`.
pub(super) fn each_string(value: &Value, f: &mut impl FnMut(&str)) {
    match value {
        Value::String(s) => f(s),
        Value::Array(a) => a.iter().for_each(|v| each_string(v, f)),
        Value::Object(o) => o.values().for_each(|v| each_string(v, f)),
        _ => {}
    }
}

/// The links and images a reader gets from `html`. It reads the sanitiser's
/// output, where tags are lower case and attribute values double-quoted.
fn markup(html: &str, raw: bool, out: &mut Inventory) {
    let shown = vyasa_themes::shown_html(html, raw);
    for (at, _) in shown.match_indices("<a ") {
        let Some((tag, rest)) = shown[at..].split_once('>') else {
            continue;
        };
        let inside = rest.split("</a>").next().unwrap_or(rest);
        // An anchor with nothing to click is no link.
        if inside.contains("<img") || has_text(inside) {
            if let Some(href) = attribute(tag, "href") {
                add(out, Kept::Link(href));
            }
        }
    }
    for (at, _) in shown.match_indices("<img ") {
        if let Some(tag) = shown[at..].split('>').next() {
            if let Some(src) = attribute(tag, "src") {
                add(out, Kept::Medium(src));
            }
        }
    }
}

fn has_text(html: &str) -> bool {
    let mut in_tag = false;
    let plain: String = html
        .chars()
        .filter(|&c| match c {
            '<' => {
                in_tag = true;
                false
            }
            '>' => {
                in_tag = false;
                false
            }
            _ => !in_tag,
        })
        .collect();
    !plain
        .replace("&nbsp;", " ")
        .chars()
        .all(|c| c.is_whitespace() || matches!(c, '\u{ad}' | '\u{200b}'))
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let value = tag
        .split_once(&format!(" {name}=\""))?
        .1
        .split('"')
        .next()?;
    Some(
        value
            .replace("&quot;", "\"")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&nbsp;", "\u{a0}")
            .replace("&amp;", "&"),
    )
}
