//! Every link a reader gets from a page, with the block that holds it.
//!
//! Fields are read per block kind, as the renderer reads them, and pass
//! through the renderer's own sanitiser first: a link the sanitiser drops
//! is not on the page. Links that only exist once a page is served (saved
//! patterns, forms, plugin output) are not in the stored document and are
//! not listed.

use std::cell::RefCell;

use chrono::{DateTime, Utc};
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use serde_json::Value;
use vyasa_core::{Block, BlockDocument, BlockKind};
use vyasa_themes::{resolve_embed_url, shown_html, timed_is_open, EmbedOutcome};

/// One link on a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundLink {
    /// The block that holds it, as child indexes from the top of the document.
    pub block: Vec<usize>,
    /// The address as written.
    pub href: String,
    /// The text of the link, with runs of white space made one space.
    pub text: String,
}

/// The links a reader of `doc` gets at `now`, in reading order.
#[must_use]
pub fn links(doc: &BlockDocument, now: DateTime<Utc>) -> Vec<FoundLink> {
    let mut out = Vec::new();
    visit(doc, now, &mut |block, path, place| {
        for piece in pieces(block, place) {
            match piece {
                Piece::Html(html) => scan(&html, path, &mut out),
                Piece::Link { href, text } => push(path, &href, &text, &mut out),
            }
        }
    });
    out
}

/// Calls `see` for each block a reader gets at `now`, in reading order, with
/// its path of indexes and how it is shown.
pub(super) fn visit(
    doc: &BlockDocument,
    now: DateTime<Utc>,
    see: &mut dyn FnMut(&Block, &[usize], Place),
) {
    walk(&doc.blocks, Place::Own, &mut Vec::new(), now, see);
}

/// How a block is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// As its own kind.
    Own,
    /// Inside a list or footnotes: its text as an item, whatever its kind.
    Item,
    /// Inside a gallery: its picture, not its caption.
    Picture,
}

fn walk(
    blocks: &[Block],
    inside: Place,
    path: &mut Vec<usize>,
    now: DateTime<Utc>,
    see: &mut dyn FnMut(&Block, &[usize], Place),
) {
    for (index, block) in blocks.iter().enumerate() {
        path.push(index);
        if block.kind == BlockKind::Timed {
            if timed_is_open(&block.attrs, now) {
                walk(&block.children, inside, path, now, see);
            }
        } else {
            // A list inside a list is a list again.
            let place = if inside == Place::Item && block.kind == BlockKind::List {
                Place::Own
            } else {
                inside
            };
            see(block, path, place);
            if place != Place::Item {
                let below = match block.kind {
                    BlockKind::List | BlockKind::Footnotes => Place::Item,
                    BlockKind::Gallery => Place::Picture,
                    _ => place,
                };
                walk(&block.children, below, path, now, see);
            }
        }
        path.pop();
    }
}

/// Something a block shows: HTML as the reader gets it, or a link the block
/// writes itself.
pub(super) enum Piece {
    Html(String),
    Link { href: String, text: String },
}

/// What a block's own attributes show.
pub(super) fn pieces(block: &Block, place: Place) -> Vec<Piece> {
    let attrs = &block.attrs;
    let string = |name: &str| attrs.get(name).and_then(Value::as_str);
    let mut out = Vec::new();
    let field = |out: &mut Vec<Piece>, name: &str| {
        if let Some(html) = string(name) {
            out.push(Piece::Html(shown_html(html, false)));
        }
    };
    match place {
        Place::Own => {}
        Place::Item => {
            field(&mut out, "text");
            return out;
        }
        Place::Picture => return out,
    }
    match block.kind {
        BlockKind::Paragraph | BlockKind::Heading | BlockKind::Cover | BlockKind::MediaText => {
            field(&mut out, "text");
        }
        BlockKind::Quote => {
            field(&mut out, "text");
            field(&mut out, "citation");
        }
        BlockKind::Callout => field(&mut out, "title"),
        BlockKind::Details => field(&mut out, "summary"),
        BlockKind::Image | BlockKind::Video | BlockKind::Audio => field(&mut out, "caption"),
        BlockKind::File => {
            if let Some(url) = string("url") {
                out.push(Piece::Link {
                    href: url.to_owned(),
                    text: string("caption").unwrap_or("").to_owned(),
                });
            }
        }
        BlockKind::Table => {
            let header = attrs.get("header").and_then(Value::as_array);
            let rows = attrs.get("rows").and_then(Value::as_array);
            let cells = header.into_iter().flatten().chain(
                rows.into_iter()
                    .flatten()
                    .filter_map(Value::as_array)
                    .flatten(),
            );
            for cell in cells.filter_map(Value::as_str) {
                out.push(Piece::Html(shown_html(cell, false)));
            }
            field(&mut out, "caption");
        }
        BlockKind::Button => {
            if let Some(href) = string("href") {
                let label = shown_html(string("label").unwrap_or(""), false);
                out.push(Piece::Link {
                    href: href.to_owned(),
                    text: plain(&label),
                });
            }
        }
        BlockKind::Embed => {
            // An address no provider embeds is shown as a link to itself.
            if let Some(url) = string("url") {
                if matches!(resolve_embed_url(url), EmbedOutcome::Link) {
                    out.push(Piece::Link {
                        href: url.to_owned(),
                        text: url.to_owned(),
                    });
                }
            }
            field(&mut out, "caption");
        }
        BlockKind::Code => {
            if let Some(code) = string("code") {
                // Shown as text: no link can come of it.
                out.push(Piece::Html(code.replace('&', "&amp;").replace('<', "&lt;")));
            }
        }
        BlockKind::Html => {
            if let Some(html) = string("html") {
                out.push(Piece::Html(shown_html(html, true)));
            }
        }
        _ => {}
    }
    out
}

fn push(path: &[usize], href: &str, text: &str, out: &mut Vec<FoundLink>) {
    out.push(FoundLink {
        block: path.to_vec(),
        href: href.to_owned(),
        text: text.split_whitespace().collect::<Vec<_>>().join(" "),
    });
}

/// The words of some HTML and the links in it.
#[derive(Default)]
pub(super) struct Read {
    /// The text outside tags.
    pub(super) text: String,
    /// Each link's address and the range of `text` it covers.
    pub(super) links: Vec<(String, usize, usize)>,
    open: Option<(String, usize)>,
}

impl Read {
    fn close(&mut self) {
        if let Some((href, start)) = self.open.take() {
            self.links.push((href, start, self.text.len()));
        }
    }
}

struct Sink(RefCell<Read>);

impl TokenSink for Sink {
    type Handle = ();

    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let mut read = self.0.borrow_mut();
        match token {
            Token::CharacterTokens(chars) => read.text.push_str(&chars),
            Token::TagToken(tag) if &*tag.name == "a" => {
                read.close();
                if tag.kind == TagKind::StartTag {
                    let href = tag.attrs.iter().find(|a| &*a.name.local == "href");
                    read.open = href.map(|a| (a.value.to_string(), read.text.len()));
                }
            }
            _ => {}
        }
        TokenSinkResult::Continue
    }
}

/// Tokenizes HTML the sanitiser has already written out.
pub(super) fn read(html: &str) -> Read {
    let input = BufferQueue::default();
    input.push_back(StrTendril::from_slice(html));
    let tokenizer = Tokenizer::new(Sink(RefCell::default()), TokenizerOpts::default());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    let mut read = tokenizer.sink.0.take();
    read.close();
    read
}

fn scan(html: &str, path: &[usize], out: &mut Vec<FoundLink>) {
    // Most fields have no link.
    if !html.contains("<a ") {
        return;
    }
    let read = read(html);
    for (href, start, end) in &read.links {
        push(path, href, &read.text[*start..*end], out);
    }
}

/// The words of HTML the sanitiser has written out, without its tags.
pub(super) fn plain(html: &str) -> String {
    read(html).text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;

    use super::*;

    fn found(blocks: &Value) -> Vec<FoundLink> {
        let doc = BlockDocument::from_json(json!({"schema_version": 1, "blocks": blocks})).unwrap();
        links(&doc, Utc::now())
    }

    fn a(to: &str) -> String {
        format!("<a href=\"/{to}\">{to}</a>")
    }

    #[test]
    fn links_are_found_in_every_place() {
        let found = found(&json!([
            {"kind": "paragraph", "attrs": {"text": a("paragraph")}},
            {"kind": "heading", "attrs": {"level": 2, "text": a("heading")}},
            {"kind": "list", "attrs": {}, "children": [
                {"kind": "paragraph", "attrs": {"text": a("item")}},
                {"kind": "list", "attrs": {}, "children": [
                    {"kind": "paragraph", "attrs": {"text": a("nested")}}
                ]}
            ]},
            {"kind": "quote", "attrs": {"text": a("quote"), "citation": a("citation")}},
            {"kind": "table", "attrs": {
                "header": [a("header")], "rows": [[a("cell")]], "caption": a("table")
            }},
            {"kind": "image", "attrs": {"url": "/i.png", "caption": a("caption")}},
            {"kind": "callout", "attrs": {"title": a("title")}, "children": [
                {"kind": "paragraph", "attrs": {"text": a("inside")}}
            ]},
            {"kind": "details", "attrs": {"summary": a("summary")}},
            {"kind": "buttons", "attrs": {}, "children": [
                {"kind": "button", "attrs": {"label": "button", "href": "/button"}}
            ]},
            {"kind": "footnotes", "attrs": {}, "children": [
                {"kind": "paragraph", "attrs": {"text": a("footnote")}}
            ]},
            {"kind": "html", "attrs": {"html": format!("<div><p>{}</p></div>", a("raw"))}}
        ]));
        let hrefs: Vec<&str> = found.iter().map(|l| &l.href[1..]).collect();
        assert_eq!(
            hrefs,
            [
                "paragraph",
                "heading",
                "item",
                "nested",
                "quote",
                "citation",
                "header",
                "cell",
                "table",
                "caption",
                "title",
                "inside",
                "summary",
                "button",
                "footnote",
                "raw"
            ]
        );
        assert!(found.iter().all(|l| l.text == l.href[1..]));
        assert_eq!(found[3].block, [2, 1, 0]);
    }

    #[test]
    fn a_link_keeps_its_whole_text_and_address() {
        let found = found(&json!([{"kind": "paragraph", "attrs": {
            "text": "See <a href=\"/a?x=1&amp;y=2\"> read\n <em>this</em></a> today"
        }}]));
        assert_eq!(found[0].href, "/a?x=1&y=2");
        assert_eq!(found[0].text, "read this");
    }

    #[test]
    fn what_a_reader_does_not_get_is_not_listed() {
        let found = found(&json!([
            {"kind": "code", "attrs": {"code": "<a href=\"/code\">x</a>"}},
            {"kind": "html", "attrs": {"html": "<!-- <a href=\"/comment\">x</a> -->"}},
            {"kind": "timed", "attrs": {"from": "2999-01-01T00:00:00Z"}, "children": [
                {"kind": "paragraph", "attrs": {"text": a("later")}}
            ]}
        ]));
        assert_eq!(found, []);
    }
}
