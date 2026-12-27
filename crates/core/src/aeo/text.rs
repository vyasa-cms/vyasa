//! The words of a block as a reader sees them.

use crate::block::Block;

/// All text of a block and its children: prose, titles, captions, code and
/// table cells, one piece per line.
#[must_use]
pub fn block_text(block: &Block) -> String {
    let mut out = String::new();
    collect(block, &mut out);
    out
}

fn collect(block: &Block, out: &mut String) {
    for key in [
        "title",
        "summary",
        "text",
        "definition",
        "label",
        "caption",
        "citation",
    ] {
        if let Some(html) = block.attrs.get(key).and_then(serde_json::Value::as_str) {
            push(&plain(html), out);
        }
    }
    if let Some(code) = block.attrs.get("code").and_then(serde_json::Value::as_str) {
        push(code, out);
    }
    for key in ["header", "rows"] {
        if let Some(value) = block.attrs.get(key) {
            cells(value, out);
        }
    }
    for child in &block.children {
        collect(child, out);
    }
}

fn cells(value: &serde_json::Value, out: &mut String) {
    match value {
        serde_json::Value::String(html) => push(&plain(html), out),
        serde_json::Value::Number(n) => push(&n.to_string(), out),
        serde_json::Value::Array(items) => items.iter().for_each(|v| cells(v, out)),
        _ => {}
    }
}

fn push(text: &str, out: &mut String) {
    if !text.trim().is_empty() {
        out.push_str(text.trim());
        out.push('\n');
    }
}

/// Inline HTML as plain text. A `<` that opens no tag stays.
pub(crate) fn plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if !opens_tag(rest) {
            out.push('<');
            rest = &rest[1..];
            continue;
        }
        // Without a `>` no later `<` is a tag either: the rest is text.
        let Some(end) = rest.find('>') else { break };
        let name = rest.as_bytes().get(1..3);
        if name.is_some_and(|n| n.eq_ignore_ascii_case(b"br")) {
            out.push(' ');
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    decode(&out)
}

/// Decodes the character references of tag-free HTML, each one once.
pub(crate) fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let (c, len) = reference(rest).unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

/// The character that the reference at the start of `text` stands for, and
/// the length of the reference.
pub(crate) fn reference(text: &str) -> Option<(char, usize)> {
    let end = text.bytes().take(12).position(|b| b == b';')?;
    let c = match &text[1..end] {
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "amp" => '&',
        name => {
            let number = name.strip_prefix('#')?;
            let (digits, radix) = number
                .strip_prefix(['x', 'X'])
                .map_or((number, 10), |hex| (hex, 16));
            if digits.starts_with('+') {
                return None;
            }
            char::from_u32(u32::from_str_radix(digits, radix).ok()?)?
        }
    };
    Some((c, end + 1))
}

/// Whether stored inline HTML holds a tag.
pub(crate) fn has_markup(html: &str) -> bool {
    // Only a `<` with a `>` after it can open a tag.
    html.rfind('>').is_some_and(|last| {
        html[..last]
            .match_indices('<')
            .any(|(at, _)| opens_tag(&html[at..]))
    })
}

/// Whether the `<` that `html` starts with is followed by a tag name.
fn opens_tag(html: &str) -> bool {
    html[1..]
        .trim_start_matches('/')
        .starts_with(|c: char| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::BlockKind;

    #[test]
    fn inline_html_becomes_words() {
        assert_eq!(plain("a <b>b</b>&amp;c<br>d"), "a b&c d");
        assert_eq!(plain("1 < 2 &amp;lt; <b"), "1 < 2 &lt; <b");
        assert!(has_markup("see <a href=\"/x\">this</a>"));
        assert!(!has_markup("1 < 2 and a &lt;b&gt;"));
        assert_eq!(plain("a<BR/>b</p>é<é>"), "a bé<é>");
        assert!(!has_markup("a > b <c"));
        assert_eq!(
            plain("&#52;&#x32;&#X2014; &#38;lt; &#+4; &x; &"),
            "42\u{2014} &lt; &#+4; &x; &"
        );
    }

    #[test]
    fn long_text_is_read_in_one_pass() {
        // Tags without an end, and many short tags: both were quadratic.
        let open = "<b".repeat(200_000);
        assert_eq!(plain(&open), open);
        assert!(!has_markup(&open));
        assert_eq!(plain(&"<b>x</b>".repeat(100_000)), "x".repeat(100_000));
    }

    #[test]
    fn every_kind_of_text_is_read() {
        let mut group = Block::new(BlockKind::Group, serde_json::json!({}));
        group.children = vec![
            Block::new(
                BlockKind::Table,
                serde_json::json!({
                    "header": ["Name"], "rows": [["Speed", 42], ["<b>Fast</b>"]], "caption": "Cap"
                }),
            ),
            Block::new(BlockKind::Code, serde_json::json!({"code": "a < b"})),
            Block::new(BlockKind::Quote, serde_json::json!({"citation": "Ada"})),
            Block::new(BlockKind::Separator, serde_json::json!({})),
        ];
        assert_eq!(
            block_text(&group),
            "Cap\nName\nSpeed\n42\nFast\na < b\nAda\n"
        );
    }
}
