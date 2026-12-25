//! The words the model writes: an excerpt and `alt` texts. Code checks them.

use serde_json::Value;

use super::html;
use crate::block::{Block, BlockKind};

/// The longest `alt`, in characters.
const MAX_ALT: usize = 125;

/// File-name words that say nothing about the picture.
const CAMERA_WORDS: [&str; 10] = [
    "img",
    "dsc",
    "dscn",
    "dscf",
    "pxl",
    "mvimg",
    "screenshot",
    "photo",
    "image",
    "scaled",
];

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
}

fn is_address(word: &str) -> bool {
    word.contains("://") || word.starts_with("www.") || word.contains('@')
}

/// The first number, name or address in `text` that `post` does not have. A
/// name is a capitalised word that does not start a sentence, so a name that
/// does is not seen here; the person who accepts the proposal is the check.
pub fn ungrounded(text: &str, post: &str) -> Option<String> {
    let known: Vec<String> = words(post).map(str::to_lowercase).collect();
    let digits: Vec<&str> = post
        .split(|c: char| !c.is_ascii_digit())
        .filter(|d| !d.is_empty())
        .collect();
    let mut starts = true;
    for raw in text.split_whitespace() {
        let word = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '/');
        let ends = raw.ends_with(['.', '!', '?']);
        let first = std::mem::replace(&mut starts, ends);
        if word.is_empty() {
            continue;
        }
        if is_address(word) {
            if !post.contains(word) {
                return Some(word.to_string());
            }
        } else if let Some(number) = word
            .split(|c: char| !c.is_ascii_digit())
            .find(|d| !d.is_empty() && !digits.contains(d))
        {
            return Some(number.to_string());
        } else if !first && word.starts_with(char::is_uppercase) && word != "I" {
            let word = word.trim_end_matches("'s").trim_end_matches("’s");
            if !known
                .iter()
                .any(|k| k.trim_end_matches("'s") == word.to_lowercase())
            {
                return Some(word.to_string());
            }
        }
    }
    None
}

/// An image that has no `alt` and is not marked as decorative.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnnamedImage {
    /// The image's file name, without path and query.
    pub file: String,
    /// The caption on the page.
    pub caption: Option<String>,
    /// The library item, when the image is one.
    pub media_id: Option<String>,
}

impl UnnamedImage {
    fn stem(&self) -> String {
        let stem = self
            .file
            .rsplit_once('.')
            .map_or(self.file.as_str(), |s| s.0);
        stem.replace(['-', '_'], " ")
    }

    /// Whether there is something to write an `alt` from: a caption, or a file
    /// name that is more than a camera's name or a number.
    #[must_use]
    pub fn has_facts(&self) -> bool {
        self.caption.is_some()
            || self
                .stem()
                .split(|c: char| !c.is_alphabetic())
                .any(|w| w.chars().count() >= 3 && !CAMERA_WORDS.contains(&&*w.to_lowercase()))
    }
}

fn unnamed(block: &Block) -> Option<UnnamedImage> {
    let attrs = &block.attrs;
    let named = attrs["alt"].as_str().is_some_and(|a| !a.trim().is_empty());
    if block.kind != BlockKind::Image || named || attrs["decorative"] == true {
        return None;
    }
    let url = attrs["url"].as_str().unwrap_or("");
    let path = url.split(['?', '#']).next().unwrap_or("");
    let text = |key: &str| {
        attrs[key]
            .as_str()
            .filter(|t| !t.trim().is_empty())
            .map(str::to_string)
    };
    Some(UnnamedImage {
        file: path.rsplit('/').next().unwrap_or("").to_string(),
        caption: text("caption"),
        media_id: text("mediaId"),
    })
}

/// The images without `alt`, in reading order.
#[must_use]
pub fn unnamed_images(blocks: &[Block]) -> Vec<UnnamedImage> {
    let mut found = Vec::new();
    for block in blocks {
        found.extend(unnamed(block));
        found.extend(unnamed_images(&block.children));
    }
    found
}

fn nth_unnamed<'a>(blocks: &'a mut [Block], number: &mut usize) -> Option<&'a mut Block> {
    for block in blocks {
        if unnamed(block).is_some() {
            if *number == 0 {
                return Some(block);
            }
            *number -= 1;
        }
        if let Some(found) = nth_unnamed(&mut block.children, number) {
            return Some(found);
        }
    }
    None
}

/// Write the `alt` of the `number`th image of [`unnamed_images`].
///
/// # Errors
/// Why the text is not written.
pub fn set_alt(
    blocks: &mut [Block],
    number: usize,
    alt: &str,
    post: &str,
) -> Result<(), &'static str> {
    let image = unnamed_images(blocks)
        .into_iter()
        .nth(number)
        .ok_or("no such image")?;
    if !image.has_facts() {
        return Err("nothing says what the image shows");
    }
    let alt = alt.trim();
    if alt.is_empty() || alt.chars().count() > MAX_ALT {
        return Err("the alt text is empty or too long");
    }
    let caption = image.caption.clone().unwrap_or_default();
    let repeats = [caption.trim(), image.file.as_str(), image.stem().as_str()]
        .iter()
        .any(|fact| alt.eq_ignore_ascii_case(fact));
    if repeats {
        return Err("the alt text only repeats the caption or the file name");
    }
    let facts = format!("{post}\n{caption}\n{}", image.stem());
    if ungrounded(alt, &facts).is_some() {
        return Err("the alt text says something the post does not");
    }
    let mut number = number;
    if let Some(block) = nth_unnamed(blocks, &mut number) {
        if let Some(attrs) = block.attrs.as_object_mut() {
            attrs.insert("alt".into(), alt.into());
        }
    }
    Ok(())
}

/// Attributes that hold an address or an id, not words.
const NOT_WORDS: [&str; 4] = ["url", "href", "src", "mediaId"];

fn push_words(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => {
            out.push_str(&html::plain(text));
            out.push('\n');
        }
        Value::Array(items) => items.iter().for_each(|item| push_words(item, out)),
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| !NOT_WORDS.contains(&key.as_str()))
            .for_each(|(_, item)| push_words(item, out)),
        _ => {}
    }
}

fn push_blocks(blocks: &[Block], out: &mut String) {
    for block in blocks {
        push_words(&block.attrs, out);
        push_blocks(&block.children, out);
    }
}

/// The words of a post, for checking what the model writes about it.
#[must_use]
pub fn post_text(title: &str, blocks: &[Block]) -> String {
    let mut out = format!("{title}\n");
    push_blocks(blocks, &mut out);
    out
}

/// Copy the media library's `alt` to the `number`th image of
/// [`unnamed_images`].
pub fn set_library_alt(blocks: &mut [Block], number: usize, alt: &str) {
    let mut number = number;
    if let Some(block) = nth_unnamed(blocks, &mut number) {
        if let Some(attrs) = block.attrs.as_object_mut() {
            attrs.insert("alt".into(), alt.trim().into());
        }
    }
}
