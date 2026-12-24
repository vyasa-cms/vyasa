//! The words of a block as a reader sees them.

use crate::block::Block;

/// All text of a block and its children: prose, titles, captions, code and
/// table cells, one piece per line.
pub(crate) fn block_text(block: &Block) -> String {
    let mut out = String::new();
    collect(block, &mut out);
    out
}

fn collect(block: &Block, out: &mut String) {
    for key in ["title", "summary", "text", "definition", "label", "caption"] {
        if let Some(html) = block.attrs.get(key).and_then(serde_json::Value::as_str) {
            push(&plain(html), out);
        }
    }
    if let Some(code) = block.attrs.get("code").and_then(serde_json::Value::as_str) {
        push(code, out);
    }
    if let Some(rows) = block.attrs.get("rows") {
        cells(rows, out);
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

/// The entities stored inline HTML uses, and what they stand for.
/// `&amp;` is last, or `&amp;lt;` would come out as a tag.
pub(crate) const ENTITIES: [(&str, &str); 7] = [
    ("&lt;", "<"),
    ("&gt;", ">"),
    ("&quot;", "\""),
    ("&#39;", "'"),
    ("&#x27;", "'"),
    ("&nbsp;", "\u{a0}"),
    ("&amp;", "&"),
];

/// Text with its entities replaced.
pub(crate) fn decode(text: &str) -> String {
    ENTITIES
        .iter()
        .fold(text.to_owned(), |text, (entity, c)| text.replace(entity, c))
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
                serde_json::json!({"rows": [["Speed", 42], ["<b>Fast</b>"]], "caption": "Cap"}),
            ),
            Block::new(BlockKind::Code, serde_json::json!({"code": "a < b"})),
            Block::new(BlockKind::Separator, serde_json::json!({})),
        ];
        assert_eq!(block_text(&group), "Cap\nSpeed\n42\nFast\na < b\n");
    }
}
