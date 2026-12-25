//! Reading the small rich-text HTML of a block: tags, line breaks, entities.

/// One piece of rich text.
pub(super) enum Piece<'a> {
    /// A tag, with its angle brackets.
    Tag(&'a str),
    /// Text between tags, entities still encoded.
    Text(&'a str),
}

pub(super) fn pieces(mut html: &str) -> Vec<Piece<'_>> {
    let mut out = Vec::new();
    while let Some(start) = html.find('<') {
        let Some(length) = html[start..].find('>') else {
            break;
        };
        if start > 0 {
            out.push(Piece::Text(&html[..start]));
        }
        out.push(Piece::Tag(&html[start..=start + length]));
        html = &html[start + length + 1..];
    }
    if !html.is_empty() {
        out.push(Piece::Text(html));
    }
    out
}

/// The lower-case name of a tag, and whether it closes one.
pub(super) fn tag_name(tag: &str) -> (String, bool) {
    let inner = tag.trim_start_matches('<');
    let closing = inner.starts_with('/');
    let name = inner
        .trim_start_matches('/')
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    (name, closing)
}

/// Whether every tag opened in `html` is closed in it, in order.
pub(super) fn balanced(html: &str) -> bool {
    let mut open = Vec::new();
    for piece in pieces(html) {
        let Piece::Tag(tag) = piece else { continue };
        let (name, closing) = tag_name(tag);
        if closing {
            if open.pop() != Some(name) {
                return false;
            }
        } else if name != "br" && !tag.ends_with("/>") {
            open.push(name);
        }
    }
    open.is_empty()
}

/// The lines of a rich text, split at `<br>` and newlines.
pub(super) fn lines(html: &str) -> Vec<String> {
    let mut lines = vec![String::new()];
    // The newline that follows a `<br>` in the source is the same line break.
    let mut after_break = false;
    for piece in pieces(html) {
        let follows = std::mem::take(&mut after_break);
        match piece {
            Piece::Tag(tag) if tag_name(tag).0 == "br" => {
                after_break = true;
                lines.push(String::new());
            }
            Piece::Tag(tag) => lines.last_mut().into_iter().for_each(|l| l.push_str(tag)),
            Piece::Text(mut text) => {
                if follows {
                    if let Some((before, rest)) = text.split_once('\n') {
                        if before.trim().is_empty() {
                            text = rest;
                        }
                    }
                }
                for (i, part) in text.split('\n').enumerate() {
                    if i > 0 {
                        lines.push(String::new());
                    }
                    lines.last_mut().into_iter().for_each(|l| l.push_str(part));
                }
            }
        }
    }
    lines
}

/// Text with its character references read. An unknown one stays as written.
pub(super) fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let read = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => '\u{a0}',
                _ => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, end))
        });
        if let Some((c, end)) = read {
            out.push(c);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// The words a reader sees: no tags, line breaks as newlines.
pub(super) fn plain(html: &str) -> String {
    pieces(html)
        .into_iter()
        .map(|piece| match piece {
            Piece::Tag(tag) if tag_name(tag).0 == "br" => "\n".to_string(),
            Piece::Tag(_) => String::new(),
            Piece::Text(text) => decode(text),
        })
        .collect()
}

/// Whether the text has a tag other than the ones named.
pub(super) fn has_tag_beyond(html: &str, allowed: &[&str]) -> bool {
    pieces(html).iter().any(
        |piece| matches!(piece, Piece::Tag(tag) if !allowed.contains(&tag_name(tag).0.as_str())),
    )
}
