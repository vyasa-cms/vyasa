//! The links in a block's stored inline HTML, by place and by number.

use std::ops::Range;

use serde_json::Value;

use crate::aeo::text::{decode, plain, ENTITIES};
use crate::block::{Block, BlockKind};
use crate::docs_bundles::chrome::escape;

/// A piece of inline HTML in a block's own attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Field {
    Key(&'static str),
    Header(usize),
    Cell(usize, usize),
}

impl Field {
    pub(super) fn get(self, block: &Block) -> &str {
        let attrs = &block.attrs;
        match self {
            Self::Key(key) => attrs.get(key),
            Self::Header(column) => attrs.get("header").and_then(|h| h.get(column)),
            Self::Cell(row, column) => attrs
                .get("rows")
                .and_then(|rows| rows.get(row)?.get(column)),
        }
        .and_then(Value::as_str)
        .unwrap_or("")
    }

    pub(super) fn set(self, block: &mut Block, html: String) {
        let attrs = &mut block.attrs;
        let slot = match self {
            Self::Key(key) => attrs.get_mut(key),
            Self::Header(column) => attrs.get_mut("header").and_then(|h| h.get_mut(column)),
            Self::Cell(row, column) => attrs
                .get_mut("rows")
                .and_then(|rows| rows.get_mut(row)?.get_mut(column)),
        };
        if let Some(slot) = slot {
            *slot = Value::String(html);
        }
    }
}

/// The inline HTML of a block itself, in reading order. Raw HTML, code and
/// a plugin's own attributes are not the host's to read.
pub(super) fn fields(block: &Block) -> Vec<Field> {
    if matches!(
        block.kind,
        BlockKind::Html
            | BlockKind::Code
            | BlockKind::Plugin
            | BlockKind::Pattern
            | BlockKind::Embed
            | BlockKind::Form
            | BlockKind::Button
    ) {
        return Vec::new();
    }
    let is_text = |key: &&str| block.attrs.get(*key).is_some_and(Value::is_string);
    let mut out: Vec<Field> = ["title", "summary", "text", "citation"]
        .into_iter()
        .filter(is_text)
        .map(Field::Key)
        .collect();
    if block.kind == BlockKind::Table {
        let list = |value: Option<&Value>| value.and_then(Value::as_array).map_or(0, Vec::len);
        out.extend((0..list(block.attrs.get("header"))).map(Field::Header));
        let rows = block.attrs.get("rows");
        for row in 0..list(rows) {
            let columns = list(rows.and_then(|r| r.get(row)));
            out.extend((0..columns).map(|column| Field::Cell(row, column)));
        }
    }
    out.extend(Some("caption").filter(is_text).map(Field::Key));
    out
}

/// One link of a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Link {
    /// `None` for a button, which is a link as a whole.
    pub(super) place: Option<Place>,
    pub(super) words: String,
    pub(super) target: String,
}

/// Where a link sits: byte ranges in the HTML of one field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Place {
    /// Index in [`fields`].
    pub(super) field: usize,
    pub(super) open: Range<usize>,
    pub(super) inner: Range<usize>,
    pub(super) close: Range<usize>,
}

/// The links of a block itself, in reading order.
pub(super) fn links(block: &Block) -> Vec<Link> {
    if block.kind == BlockKind::Button {
        let attr = |key| block.attrs.get(key).and_then(Value::as_str).unwrap_or("");
        return vec![Link {
            place: None,
            words: attr("label").to_owned(),
            target: attr("href").trim().to_owned(),
        }];
    }
    let mut out = Vec::new();
    for (index, field) in fields(block).into_iter().enumerate() {
        let html = field.get(block);
        let mut opened: Option<(Range<usize>, String)> = None;
        for piece in pieces(html) {
            let Piece::Tag(at) = piece else { continue };
            match tag_name(&html[at.clone()]).as_str() {
                "a" => opened = href(&html[at.clone()]).map(|target| (at, target)),
                "/a" => {
                    if let Some((open, target)) = opened.take() {
                        let inner = open.end..at.start;
                        out.push(Link {
                            words: plain(&html[inner.clone()]),
                            target,
                            place: Some(Place {
                                field: index,
                                open,
                                inner,
                                close: at,
                            }),
                        });
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Gives link `number` of `block` new words, as plain text.
pub(super) fn set_words(block: &mut Block, number: usize, words: &str) {
    match links(block).into_iter().nth(number).map(|link| link.place) {
        Some(Some(place)) => {
            let field = fields(block)[place.field];
            let mut html = field.get(block).to_owned();
            html.replace_range(place.inner, &escape(words));
            field.set(block, html);
        }
        Some(None) => block.attrs["label"] = Value::String(words.to_owned()),
        None => {}
    }
}

/// Takes the tags of link `number` away and leaves its words. Returns its
/// opening tag.
pub(super) fn unwrap(block: &mut Block, number: usize) -> Option<String> {
    let place = links(block).into_iter().nth(number)?.place?;
    let field = fields(block)[place.field];
    let mut html = field.get(block).to_owned();
    let open = html[place.open.clone()].to_owned();
    html.replace_range(place.close, "");
    html.replace_range(place.open, "");
    field.set(block, html);
    Some(open)
}

/// Every place in the block where `words` stand as text, outside links and
/// code: the index of the field and the byte range in its HTML.
pub(super) fn find(block: &Block, words: &str) -> Vec<(usize, Range<usize>)> {
    let wanted: Vec<char> = words.trim().chars().map(same_space).collect();
    let mut out = Vec::new();
    if wanted.is_empty() {
        return out;
    }
    for (index, field) in fields(block).into_iter().enumerate() {
        let html = field.get(block);
        let mut inside = 0_usize;
        for piece in pieces(html) {
            match piece {
                Piece::Tag(at) => match tag_name(&html[at]).as_str() {
                    "a" | "code" => inside += 1,
                    "/a" | "/code" => inside = inside.saturating_sub(1),
                    _ => {}
                },
                Piece::Text(at) if inside == 0 => {
                    let found = find_in_text(&html[at.clone()], &wanted);
                    out.extend(
                        found
                            .into_iter()
                            .map(|r| (index, at.start + r.start..at.start + r.end)),
                    );
                }
                Piece::Text(_) => {}
            }
        }
    }
    out
}

/// Moves the link `from` onto the words at `to`. The words it had stay as
/// text.
pub(super) fn move_to(block: &mut Block, from: &Place, to: &(usize, Range<usize>)) {
    let all = fields(block);
    let source = all[from.field].get(block).to_owned();
    let open = &source[from.open.clone()];
    let close = &source[from.close.clone()];
    let mut edits = vec![
        (from.field, from.open.clone(), ""),
        (from.field, from.close.clone(), ""),
        (to.0, to.1.start..to.1.start, open),
        (to.0, to.1.end..to.1.end, close),
    ];
    // From the back, so an edit does not shift the ones still to come. At one
    // place the removal goes first, or it would take what was just put there.
    edits.sort_by_key(|(_, at, _)| std::cmp::Reverse((at.start, at.end)));
    for (field, at, with) in edits {
        let mut html = all[field].get(block).to_owned();
        html.replace_range(at, with);
        all[field].set(block, html);
    }
}

enum Piece {
    Tag(Range<usize>),
    Text(Range<usize>),
}

/// Inline HTML as tags and the text between them.
fn pieces(html: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut text = 0;
    for tag in tags(html).into_iter().rev() {
        // A `<` inside the attribute of the tag before it.
        if tag.start < text {
            continue;
        }
        if text < tag.start {
            out.push(Piece::Text(text..tag.start));
        }
        text = tag.end;
        out.push(Piece::Tag(tag));
    }
    if text < html.len() {
        out.push(Piece::Text(text..html.len()));
    }
    out
}

/// Every `<` that starts a tag, up to the end of that tag, the last one first.
/// A `>` inside a quoted attribute does not end a tag. One pass from the end,
/// so that a text full of tags that never end is not read again for each.
fn tags(html: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    // Where a tag ends that is read from here on: outside quotes, inside
    // double quotes and inside single quotes.
    let (mut plain, mut double, mut single) = (None, None, None);
    for (at, c) in html.char_indices().rev() {
        match c {
            '>' => plain = Some(at + 1),
            '"' => std::mem::swap(&mut plain, &mut double),
            '\'' => std::mem::swap(&mut plain, &mut single),
            '<' => {
                let rest = &html[at + 1..];
                let name = rest.strip_prefix('/').unwrap_or(rest);
                if let Some(end) =
                    plain.filter(|_| name.starts_with(|c: char| c.is_ascii_alphabetic()))
                {
                    out.push(at..end);
                }
            }
            _ => {}
        }
    }
    out
}

/// `a` for `<a href="/x">`, `/a` for `</a>`.
fn tag_name(tag: &str) -> String {
    let (slash, rest) = match tag[1..].strip_prefix('/') {
        Some(rest) => ("/", rest),
        None => ("", &tag[1..]),
    };
    let name: String = rest
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    format!("{slash}{}", name.to_ascii_lowercase())
}

/// The target of an opening `a` tag, if it has one.
fn href(tag: &str) -> Option<String> {
    let mut rest = tag[2..].trim_end_matches('>');
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/');
        if rest.is_empty() {
            return None;
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        let after = rest[end..].trim_start();
        let value;
        if let Some(assigned) = after.strip_prefix('=') {
            let assigned = assigned.trim_start();
            let quote = assigned.chars().next().filter(|c| matches!(c, '"' | '\''));
            let (start, stop) = match quote {
                Some(q) => (1, assigned[1..].find(q).map_or(assigned.len(), |i| i + 1)),
                None => (
                    0,
                    assigned.find(char::is_whitespace).unwrap_or(assigned.len()),
                ),
            };
            value = &assigned[start..stop];
            rest = assigned[stop..].trim_start_matches(|c| Some(c) == quote);
        } else {
            value = "";
            // An `=` with no name before it would leave `rest` as it is.
            rest = after;
        }
        if name.eq_ignore_ascii_case("href") {
            return Some(decode(value).trim().to_owned());
        }
    }
}

fn same_space(c: char) -> char {
    if c.is_whitespace() {
        ' '
    } else {
        c
    }
}

/// The byte ranges in `html`, a text without tags, that read as `wanted`
/// and do not cut a word.
fn find_in_text(html: &str, wanted: &[char]) -> Vec<Range<usize>> {
    let mut text: Vec<(char, Range<usize>)> = Vec::new();
    let mut at = 0;
    while let Some(c) = html[at..].chars().next() {
        let rest = &html[at..];
        let entity = ENTITIES.iter().find(|(name, _)| rest.starts_with(name));
        let (c, len) = match entity {
            Some((name, decoded)) => (decoded.chars().next().unwrap_or(c), name.len()),
            None => (c, c.len_utf8()),
        };
        text.push((same_space(c), at..at + len));
        at += len;
    }
    let joins = |a: Option<&(char, Range<usize>)>, b: char| {
        b.is_alphanumeric() && a.is_some_and(|(c, _)| c.is_alphanumeric())
    };
    let (first, last) = (wanted[0], wanted[wanted.len() - 1]);
    text.windows(wanted.len())
        .enumerate()
        .filter(|(_, window)| window.iter().map(|(c, _)| c).eq(wanted))
        .filter(|(i, window)| {
            let before = i.checked_sub(1).and_then(|b| text.get(b));
            !joins(before, first) && !joins(text.get(i + window.len()), last)
        })
        .map(|(_, window)| window[0].1.start..window[window.len() - 1].1.end)
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn paragraph(html: &str) -> Block {
        Block::new(BlockKind::Paragraph, json!({ "text": html }))
    }

    #[test]
    fn a_link_is_read_with_its_words_and_target() {
        let block = paragraph(
            "1 < 2 <a title=\"a > b\" href='/x?a=1&amp;b=2'><b>the</b> docs</a> <a id=\"n\">no</a>",
        );
        let found = links(&block);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].words, "the docs");
        assert_eq!(found[0].target, "/x?a=1&b=2");
    }

    #[test]
    fn odd_tags_are_read_to_their_end() {
        assert_eq!(href("<a href=/x>"), Some("/x".to_owned()));
        assert_eq!(
            href("<a data-href=\"/y\" HREF = \"/x\">"),
            Some("/x".to_owned())
        );
        assert_eq!(href("<a =\"x\" / hidden>"), None);
        assert!(links(&paragraph("<a href=\"/x\">open")).is_empty());
    }

    #[test]
    fn a_tag_that_never_ends_is_text() {
        let read = |html: &str| -> Vec<String> {
            pieces(html)
                .into_iter()
                .map(|piece| match piece {
                    Piece::Tag(at) => format!("tag {}", &html[at]),
                    Piece::Text(at) => format!("text {}", &html[at]),
                })
                .collect()
        };
        assert_eq!(
            read("<b>x</b> <a"),
            ["tag <b>", "text x", "tag </b>", "text  <a"]
        );
        // The quote of the first `<a` never closes, the tag after it does.
        assert_eq!(read("<a \"<b>x"), ["text <a \"", "tag <b>", "text x"]);
        assert_eq!(read("<a t='<b>'>x"), ["tag <a t='<b>'>", "text x"]);
        assert_eq!(read("1 < 2 > <3>"), ["text 1 < 2 > <3>"]);
        // Reading on to the end for each of these would take minutes.
        for end in ["", "\">"] {
            let html = "<a".repeat(500_000) + end;
            assert_eq!(pieces(&html).len(), 1);
        }
    }

    #[test]
    fn words_are_found_as_text_only() {
        let block = paragraph(
            "Q&amp;A page, <a href=\"/x\">Q&amp;A page</a>, <code>Q&amp;A page</code>, Q&amp;A pages",
        );
        assert_eq!(find(&block, "Q&A page"), vec![(0, 0..12)]);
        assert!(find(&block, " ").is_empty());
    }

    #[test]
    fn a_link_moves_next_to_itself_and_across_cells() {
        for (html, moved) in [
            (
                "the docs<a href=\"/x\">here</a>",
                "<a href=\"/x\">the docs</a>here",
            ),
            (
                "<a href=\"/x\">here</a> the docs",
                "here <a href=\"/x\">the docs</a>",
            ),
        ] {
            let mut block = paragraph(html);
            let place = links(&block)[0].place.clone().expect("in text");
            let to = find(&block, "the docs").remove(0);
            move_to(&mut block, &place, &to);
            assert_eq!(block.attrs["text"], moved);
        }
        let mut table = Block::new(
            BlockKind::Table,
            json!({"rows": [["Setup guide", "<a href=\"/x\">here</a>"]]}),
        );
        let place = links(&table)[0].place.clone().expect("in text");
        let to = find(&table, "Setup guide").remove(0);
        move_to(&mut table, &place, &to);
        assert_eq!(
            table.attrs["rows"],
            json!([["<a href=\"/x\">Setup guide</a>", "here"]])
        );
    }
}
