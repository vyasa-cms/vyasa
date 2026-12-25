//! The four repairs. Each returns the new blocks for the ones it was given, or
//! why it will not make them.

use serde_json::json;

use super::html::{balanced, decode, has_tag_beyond, lines, pieces, plain, tag_name, Piece};
use crate::block::{validate, Block, BlockKind};

/// Formatting that can be dropped from code without losing a link or an image.
const DROPPABLE_IN_CODE: [&str; 6] = ["br", "b", "i", "em", "strong", "code"];

fn paragraph(block: &Block) -> Result<&str, &'static str> {
    match (block.kind, block.attrs["text"].as_str()) {
        (BlockKind::Paragraph, Some(text)) if block.children.is_empty() => Ok(text),
        _ => Err("not a paragraph"),
    }
}

fn paragraphs(blocks: &[Block]) -> Result<Vec<&str>, &'static str> {
    blocks.iter().map(paragraph).collect()
}

/// The inside of `text` when one `<strong>` or `<b>` holds all of it.
fn wholly_bold(text: &str) -> Option<&str> {
    let text = text.trim();
    ["strong", "b"].iter().find_map(|name| {
        let inner = text
            .strip_prefix(&format!("<{name}>"))?
            .strip_suffix(&format!("</{name}>"))?;
        // `<b>a</b> and <b>c</b>` strips to a text that is not balanced.
        balanced(inner).then_some(inner)
    })
}

pub(super) fn heading(block: &Block, level: u8) -> Result<Vec<Block>, &'static str> {
    let inner = wholly_bold(paragraph(block)?).ok_or("not wholly bold")?;
    if !(2..=6).contains(&level) || plain(inner).trim().is_empty() || inner.contains("<br") {
        return Err("not a heading");
    }
    Ok(vec![Block::new(
        BlockKind::Heading,
        json!({ "level": level, "text": inner }),
    )])
}

fn space_after(text: &str) -> Option<&str> {
    let rest = text
        .strip_prefix("&nbsp;")
        .or_else(|| text.strip_prefix(char::is_whitespace))?;
    Some(space_after(rest).unwrap_or(rest))
}

/// The line without its typed mark. `number` is the one an ordered list expects.
fn unmarked(line: &str, ordered: bool, number: usize) -> Option<&str> {
    let rest = if ordered {
        let rest = line.strip_prefix(&number.to_string())?;
        rest.strip_prefix(['.', ')'])?
    } else {
        line.strip_prefix(['-', '•', '*', '–', '·'])?
    };
    space_after(rest)
}

pub(super) fn list(blocks: &[Block], ordered: bool) -> Result<Vec<Block>, &'static str> {
    let mut items = Vec::new();
    for text in paragraphs(blocks)? {
        for line in lines(text) {
            let line = line.trim();
            if plain(line).trim().is_empty() && !line.contains('<') {
                continue;
            }
            let item = unmarked(line, ordered, items.len() + 1)
                .filter(|item| balanced(item) && !plain(item).trim().is_empty())
                .ok_or("a line has no list mark")?;
            items.push(Block::new(BlockKind::Paragraph, json!({ "text": item })));
        }
    }
    if items.len() < 2 {
        return Err("fewer than two items");
    }
    let mut list = Block::new(BlockKind::List, json!({ "ordered": ordered }));
    list.children = items;
    Ok(vec![list])
}

pub(super) fn code(blocks: &[Block]) -> Result<Vec<Block>, &'static str> {
    let texts = paragraphs(blocks)?;
    if texts.iter().any(|t| has_tag_beyond(t, &DROPPABLE_IN_CODE)) {
        return Err("has a link or other markup that code would lose");
    }
    let code = texts
        .iter()
        .flat_map(|t| lines(t))
        // A newline that only follows a `<br>` in the source is not a line of its own.
        .map(|line| plain(&line).replace('\u{a0}', " "))
        .collect::<Vec<_>>()
        .join("\n");
    if code.trim().is_empty() {
        return Err("no code");
    }
    Ok(vec![Block::new(BlockKind::Code, json!({ "code": code }))])
}

/// `[button url="…"]label[/button]`, one or more, and nothing else.
fn buttons(text: &str) -> Option<Vec<Block>> {
    let mut rest = text.trim();
    let mut found = Vec::new();
    while !rest.is_empty() {
        let after = rest.strip_prefix("[button url=")?;
        let quote = after.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let after = &after[1..];
        let end = after.find(quote)?;
        let href = decode(&after[..end]);
        let after = after[end + 1..].strip_prefix(']')?;
        let end = after.find("[/button]")?;
        let label = &after[..end];
        if label.contains('<') || plain(label).trim().is_empty() {
            return None;
        }
        found.push(Block::new(
            BlockKind::Button,
            json!({ "label": plain(label).trim(), "href": href }),
        ));
        rest = after[end + "[/button]".len()..].trim_start();
        while let Some(Piece::Tag(tag)) = pieces(rest).into_iter().next() {
            if tag_name(tag).0 != "br" {
                break;
            }
            rest = rest[tag.len()..].trim_start();
        }
    }
    (!found.is_empty()).then_some(found)
}

/// `[caption …]`, an image and `words[/caption]`, as the importer splits it.
fn caption(blocks: &[Block]) -> Option<Block> {
    let [open, image, close] = blocks else {
        return None;
    };
    let open = paragraph(open).ok()?.trim();
    let inside = open.strip_prefix("[caption")?.strip_suffix(']')?;
    if inside.contains(['[', ']', '<']) {
        return None;
    }
    let words = paragraph(close).ok()?.trim().strip_suffix("[/caption]")?;
    if words.contains('<') || image.kind != BlockKind::Image {
        return None;
    }
    if !image.attrs["caption"].as_str().unwrap_or("").is_empty() {
        return None;
    }
    let mut image = image.clone();
    image
        .attrs
        .as_object_mut()?
        .insert("caption".into(), plain(words).trim().into());
    Some(image)
}

pub(super) fn shortcode(blocks: &[Block]) -> Result<Vec<Block>, &'static str> {
    let made = match blocks {
        [one] => buttons(paragraph(one)?).map(|children| {
            let mut group = Block::new(BlockKind::Buttons, json!({}));
            group.children = children;
            group
        }),
        _ => caption(blocks),
    }
    .ok_or("unknown shortcode")?;
    let made = vec![made];
    validate(&made).map_err(|_| "the shortcode's address or words are not allowed")?;
    Ok(made)
}
