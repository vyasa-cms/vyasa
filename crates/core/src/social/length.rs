//! The length of a post on X as X counts it, and the links in a text.

use std::ops::Range;

use unicode_normalization::UnicodeNormalization;

/// What a link counts, however long it is.
const LINK: usize = 23;
/// Marks after an address that belong to the sentence around it.
const AFTER_LINK: &[char] = &[
    '.', ',', ';', ':', '!', '?', ')', '"', '\'', '\u{2019}', '\u{201d}',
];

/// Where the links with a scheme stand in `text`, without the punctuation
/// after them.
pub(super) fn links(text: &str) -> Vec<Range<usize>> {
    let mut found: Vec<Range<usize>> = Vec::new();
    for (at, _) in text.match_indices("://") {
        if found.last().is_some_and(|link| at < link.end) {
            continue;
        }
        let scheme = text[..at]
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric())
            .len();
        let rest = &text[scheme..];
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let link = rest[..end].trim_end_matches(AFTER_LINK);
        found.push(scheme..scheme + link.len());
    }
    found
}

/// Whether `link` is `address`. A slash at the end makes no difference.
pub(super) fn is_address(link: &str, address: &str) -> bool {
    let bare = |s: &str| {
        s.trim()
            .trim_end_matches(AFTER_LINK)
            .trim_end_matches('/')
            .to_owned()
    };
    bare(link) == bare(address)
}

/// `text` with a space in place of every link.
pub(super) fn without_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for link in links(text) {
        out.push_str(&text[from..link.start]);
        out.push(' ');
        from = link.end;
    }
    out.push_str(&text[from..]);
    out
}

/// The length of `text` as X counts it: 23 for a link, 2 for an emoji or a
/// wide character, 1 for most others.
///
/// X also turns a bare domain into a link. This count takes it as written.
#[must_use]
pub fn x_length(text: &str) -> usize {
    let text = text.trim();
    let mut total = 0;
    let mut from = 0;
    for link in links(text) {
        total += weight(&text[from..link.start]) + LINK;
        from = link.end;
    }
    total + weight(&text[from..])
}

/// The weight of a text without links. All characters of one emoji (skin
/// tone, joined emoji, flag, keycap) count 2 together.
fn weight(text: &str) -> usize {
    let mut chars = text.nfc().peekable();
    let mut total = 0;
    while let Some(c) = chars.next() {
        let marked = chars.peek() == Some(&'\u{fe0f}');
        let keycap = chars.peek() == Some(&'\u{20e3}');
        let narrow = matches!(
            c,
            '\0'..='\u{10ff}'
                | '\u{2000}'..='\u{200d}'
                | '\u{2010}'..='\u{201f}'
                | '\u{2032}'..='\u{2037}'
        );
        if narrow && !marked && !keycap {
            total += 1;
            continue;
        }
        total += 2;
        if c.is_alphabetic() {
            continue;
        }
        if is_flag_letter(c) {
            chars.next_if(|c| is_flag_letter(*c));
            continue;
        }
        while let Some(next) = chars.next_if(|c| {
            matches!(
                c,
                '\u{fe0f}' | '\u{20e3}' | '\u{200d}' | '\u{1f3fb}'..='\u{1f3ff}'
            )
        }) {
            if next == '\u{200d}' {
                chars.next_if(|c| !c.is_whitespace());
            }
        }
    }
    total
}

fn is_flag_letter(c: char) -> bool {
    matches!(c, '\u{1f1e6}'..='\u{1f1ff}')
}
