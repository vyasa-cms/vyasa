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
        if let Some(len) = tag_len(rest) {
            if rest[1..].to_ascii_lowercase().starts_with("br") {
                out.push(' ');
            }
            rest = &rest[len..];
        } else {
            out.push('<');
            rest = &rest[1..];
        }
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
    html.match_indices('<')
        .any(|(at, _)| tag_len(&html[at..]).is_some())
}

/// Length of the tag `html` starts with, if it starts with one.
fn tag_len(html: &str) -> Option<usize> {
    let name = html[1..].trim_start_matches('/');
    name.starts_with(|c: char| c.is_ascii_alphabetic())
        .then(|| html.find('>').map(|end| end + 1))
        .flatten()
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
