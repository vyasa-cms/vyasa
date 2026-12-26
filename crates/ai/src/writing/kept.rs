//! What a span of blocks holds that an edit must not lose: links, media,
//! embeds, quote sources, forms, patterns, plugin blocks and code.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;
use vyasa_core::block::{Block, BlockKind};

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

// Only what `vyasa_themes` renders for a block's kind is counted, so that an
// attribute or child moved to where no reader sees it counts as lost.
fn walk(blocks: &[Block], out: &mut Inventory) {
    for block in blocks {
        match block.kind {
            // Its attributes are the plugin's own, so it is kept whole.
            BlockKind::Plugin => {
                if let Ok(whole) = serde_json::to_string(block) {
                    add(out, Kept::Plugin(whole));
                }
            }
            BlockKind::List => list(block, out),
            BlockKind::Footnotes => {
                for child in items(&block.children) {
                    inline(&child.attrs, "text", out);
                }
            }
            BlockKind::Buttons => {
                for child in items(&block.children) {
                    if child.kind == BlockKind::Button {
                        attrs(child.kind, &child.attrs, out);
                    }
                }
            }
            BlockKind::Gallery => gallery(block, out),
            BlockKind::Group
            | BlockKind::Row
            | BlockKind::Columns
            | BlockKind::Grid
            | BlockKind::Callout
            | BlockKind::Timed
            | BlockKind::Pattern
            | BlockKind::Details => {
                attrs(block.kind, &block.attrs, out);
                walk(&block.children, out);
            }
            _ => attrs(block.kind, &block.attrs, out),
        }
    }
}

/// The items of a list, footnotes or group of buttons: a timed block among
/// them stands for its own children, as the renderer has it.
fn items(children: &[Block]) -> Vec<&Block> {
    let mut out = Vec::with_capacity(children.len());
    for child in children {
        if child.kind == BlockKind::Timed {
            out.extend(items(&child.children));
        } else {
            out.push(child);
        }
    }
    out
}

/// A list's children are its items, and a `list` child is a nested list.
fn list(block: &Block, out: &mut Inventory) {
    for child in items(&block.children) {
        if child.kind == BlockKind::List {
            list(child, out);
        } else {
            inline(&child.attrs, "text", out);
        }
    }
}

/// A gallery shows its image children, or `items` when it has none.
fn gallery(block: &Block, out: &mut Inventory) {
    let mut shown = false;
    for child in &block.children {
        if child.kind == BlockKind::Image && vyasa_themes::media_src_of(&child.attrs).is_some() {
            source(&child.attrs, out);
            shown = true;
        }
    }
    if shown {
        return;
    }
    for item in block
        .attrs
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let url = item.get("url").and_then(Value::as_str);
        if let Some(url) = url.filter(|u| u.starts_with("https://")) {
            add(out, Kept::Medium(url.to_owned()));
        }
    }
}

fn text<'a>(attrs: &'a Value, name: &str) -> Option<&'a str> {
    attrs
        .get(name)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn inline(attrs: &Value, name: &str, out: &mut Inventory) {
    if let Some(html) = text(attrs, name) {
        markup(html, false, out);
    }
}

/// The file a media block shows: its `url`, else its `mediaId`.
fn source(attrs: &Value, out: &mut Inventory) {
    let shown = vyasa_themes::media_src_of(attrs);
    let url = text(attrs, "url");
    if let Some(url) = url.filter(|u| shown.as_deref() == Some(*u)) {
        add(out, Kept::Medium(url.to_owned()));
    }
    if let Some(id) = attrs.get("mediaId").and_then(Value::as_u64) {
        let raw = format!("/api/v1/media/{id}/raw");
        // Behind another `url` the file is never shown.
        if shown.as_deref() == Some(raw.as_str()) {
            add(out, Kept::Medium(raw));
        }
    }
}

fn attrs(kind: BlockKind, attrs: &Value, out: &mut Inventory) {
    let inline_names: &[&str] = match kind {
        BlockKind::Paragraph | BlockKind::Heading | BlockKind::Cover | BlockKind::MediaText => {
            &["text"]
        }
        BlockKind::Quote => &["text", "citation"],
        BlockKind::Table
        | BlockKind::Image
        | BlockKind::Video
        | BlockKind::Audio
        | BlockKind::File
        | BlockKind::Embed => &["caption"],
        BlockKind::Callout => &["title"],
        BlockKind::Button => &["label"],
        BlockKind::Details => &["summary"],
        _ => &[],
    };
    for name in inline_names {
        inline(attrs, name, out);
    }
    match kind {
        BlockKind::Image
        | BlockKind::Video
        | BlockKind::Audio
        | BlockKind::File
        | BlockKind::Cover
        | BlockKind::MediaText => source(attrs, out),
        BlockKind::Embed => {
            if let Some(url) = text(attrs, "url") {
                add(out, Kept::Embed(url.to_owned()));
            }
        }
        BlockKind::Button => {
            if let Some(href) = text(attrs, "href") {
                add(out, Kept::Link(href.to_owned()));
            }
        }
        BlockKind::Quote => {
            if let Some(cite) = text(attrs, "cite") {
                add(out, Kept::Source(cite.to_owned()));
            }
        }
        BlockKind::Form => {
            if let Some(slug) = text(attrs, "form_slug") {
                add(out, Kept::Form(slug.to_owned()));
            }
        }
        BlockKind::Pattern => {
            if let Some(id) = attrs.get("pattern_id").filter(|v| !v.is_null()) {
                let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
                add(out, Kept::Pattern(id));
            }
        }
        BlockKind::Code => {
            if let Some(code) = text(attrs, "code") {
                add(out, Kept::Code(code.to_owned()));
            }
        }
        BlockKind::Table => {
            for name in ["header", "rows"] {
                if let Some(cells) = attrs.get(name) {
                    each_string(cells, &mut |html| markup(html, false, out));
                }
            }
        }
        BlockKind::Html => {
            if let Some(html) = text(attrs, "html") {
                markup(html, true, out);
            }
        }
        _ => {}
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
