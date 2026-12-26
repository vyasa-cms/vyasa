//! Puts a link round words that are already in a piece of inline HTML,
//! without changing any other byte of it.

use std::ops::Range;

/// Elements whose words cannot take a link.
const CLOSED: &[&str] = &["a", "button", "code", "pre", "script", "style", "textarea"];

/// Why the words cannot be linked in one piece of HTML.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Unlinkable {
    /// The words are not there.
    Absent,
    /// They are there only inside a link, a button or code.
    Closed,
    /// Formatting starts or ends in the middle of them.
    Split,
}

/// One character a reader sees, and where it was written.
struct Shown {
    c: char,
    /// The text run it belongs to; tags end a run.
    run: usize,
    closed: bool,
    source: Range<usize>,
}

/// The places in `html` where `words` stand as whole words and can take a
/// link: the byte ranges to wrap, in order.
pub(super) fn places(html: &str, words: &str) -> Result<Vec<Range<usize>>, Unlinkable> {
    let text = shown(html);
    let wanted: Vec<char> = words.chars().collect();
    let mut found = Vec::new();
    let mut why = Unlinkable::Absent;
    if wanted.is_empty() || text.len() < wanted.len() {
        return Err(why);
    }
    let word = |c: char| c.is_alphanumeric();
    let mut at = 0;
    while at + wanted.len() <= text.len() {
        let end = at + wanted.len();
        let hit = text[at..end].iter().map(|s| s.c).eq(wanted.iter().copied());
        let inside_a_word = (word(wanted[0]) && at > 0 && word(text[at - 1].c))
            || (word(wanted[wanted.len() - 1]) && text.get(end).is_some_and(|s| word(s.c)));
        if !hit || inside_a_word {
            at += 1;
            continue;
        }
        let part = &text[at..end];
        if part.iter().any(|s| s.closed) {
            why = Unlinkable::Closed;
        } else if part.iter().any(|s| s.run != part[0].run) {
            why = Unlinkable::Split;
        } else {
            let (from, to) = (part[0].source.start, part[part.len() - 1].source.end);
            if inside_reference(html, from) || inside_reference(html, to) {
                why = Unlinkable::Split;
            } else {
                found.push(from..to);
            }
        }
        at = end;
    }
    if found.is_empty() {
        Err(why)
    } else {
        Ok(found)
    }
}

/// Whether a tag at byte `at` would cut a character reference in two. A browser
/// reads more of them than [`character`] does (`&copy;`, or `&copy` with no
/// semicolon), so any run of name characters after a `&` counts as one.
fn inside_reference(html: &str, at: usize) -> bool {
    let name = |c: char| c.is_ascii_alphanumeric() || c == '#';
    // Looks back over the run of name characters only: this is asked for every
    // match, so reading the whole of what stands before would be quadratic.
    html[..at].trim_end_matches(name).ends_with('&')
        && html[at..]
            .chars()
            .next()
            .is_some_and(|c| name(c) || c == ';')
}

/// The opening tag of a link to `address`, as [`wrap`] writes it.
pub(super) fn opening_tag(address: &str) -> String {
    let address = address
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!("<a href=\"{address}\">")
}

/// `html` with a link to `address` round the bytes in `place`.
pub(super) fn wrap(html: &str, place: Range<usize>, address: &str) -> String {
    format!(
        "{}{}{}</a>{}",
        &html[..place.start],
        opening_tag(address),
        &html[place.clone()],
        &html[place.end..]
    )
}

fn shown(html: &str) -> Vec<Shown> {
    let mut out = Vec::new();
    let mut open: Vec<String> = Vec::new();
    let mut run = 0;
    let mut at = 0;
    while at < html.len() {
        let rest = &html[at..];
        if let Some(len) = tag_len(rest) {
            let tag = &rest[..len];
            let closing = tag.starts_with("</");
            let name: String = tag
                .trim_start_matches(['<', '/'])
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect::<String>()
                .to_ascii_lowercase();
            if CLOSED.contains(&name.as_str()) {
                if closing {
                    if let Some(i) = open.iter().rposition(|n| *n == name) {
                        open.truncate(i);
                    }
                } else {
                    open.push(name.clone());
                }
            }
            // A line break separates words.
            if name == "br" {
                out.push(Shown {
                    c: ' ',
                    run,
                    closed: !open.is_empty(),
                    source: at..at + len,
                });
            }
            run += 1;
            at += len;
            continue;
        }
        let (c, len) = character(rest);
        out.push(Shown {
            c,
            run,
            closed: !open.is_empty(),
            source: at..at + len,
        });
        at += len;
    }
    out
}

/// The length of the tag or comment `rest` starts with, if it starts with one.
fn tag_len(rest: &str) -> Option<usize> {
    let mut chars = rest.chars();
    if chars.next() != Some('<') {
        return None;
    }
    if rest.starts_with("<!--") {
        return Some(rest.find("-->").map_or(rest.len(), |i| i + 3));
    }
    let next = chars.next()?;
    if !(next.is_ascii_alphabetic() || matches!(next, '/' | '!' | '?')) {
        return None;
    }
    let mut quote = None;
    let mut last = ' ';
    for (i, c) in rest.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            // A quote opens a value only after `=`.
            None if matches!(c, '"' | '\'') && last == '=' => quote = Some(c),
            None if c == '>' => return Some(i + 1),
            Some(_) | None => {}
        }
        if !c.is_whitespace() {
            last = c;
        }
    }
    Some(rest.len())
}

/// The character `rest` starts with, reading a character reference as one.
fn character(rest: &str) -> (char, usize) {
    if rest.starts_with('&') {
        if let Some(end) = rest.bytes().take(12).position(|b| b == b';') {
            let name = &rest[1..end];
            let c = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => name.strip_prefix('#').and_then(|n| {
                    n.strip_prefix(['x', 'X'])
                        .map_or_else(|| n.parse().ok(), |h| u32::from_str_radix(h, 16).ok())
                        .and_then(char::from_u32)
                }),
            };
            if let Some(c) = c {
                return (c, end + 1);
            }
        }
    }
    let c = rest.chars().next().unwrap_or(' ');
    (c, c.len_utf8())
}
