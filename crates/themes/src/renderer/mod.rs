//! Block renderer: content blocks → sanitized HTML.
//!
//! Every text fragment is HTML-escaped or passed through an ammonia
//! allowlist at this boundary — the single sanitization choke point for
//! content. Layout chrome and templates never re-introduce raw strings.

pub mod blocks;
pub mod embed;
pub mod highlight;
pub mod markdown;
mod plugin_html;

pub use blocks::{
    blocks_open_now, next_timed_boundary, render_block, render_blocks, render_blocks_with_media,
    render_blocks_with_media_options, render_blocks_with_options, toc_from_blocks, RenderError,
    RenderOptions,
};
pub use plugin_html::{fill_child_slots, sanitize_docs_html, sanitize_plugin_html};

/// Maximum UTF-8 byte length of a docs heading slug id preserved by
/// `sanitize_docs_html` and emitted by `render_blocks_with_options`.
pub(crate) const DOCS_HEADING_ID_MAX_BYTES: usize = 256;

/// Plain-text projection of a JSON value (strings kept, others blanked);
/// used for TOC labels.
pub(crate) fn plain_text(v: Option<&serde_json::Value>) -> String {
    v.and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

use std::collections::{HashMap, HashSet};

/// HTML-escape untrusted text.
/// HTML-escapes text for attribute or content position. Public because
/// the host wraps plugin section output and needs the same escaper the
/// renderer trusts, not a second copy of it.
#[must_use]
pub fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn set<const N: usize>(items: [&'static str; N]) -> HashSet<&'static str> {
    items.into_iter().collect()
}

/// The first image in a document, as the URL a page would load it from.
///
/// Used for the social-card image: an entry with a picture in it should
/// share with that picture, and asking an author to set a second "SEO
/// image" for the one they already placed is a question with an obvious
/// answer.
#[must_use]
pub fn first_image(blocks: &[vyasa_core::block::Block]) -> Option<String> {
    for block in blocks {
        if block.kind == vyasa_core::BlockKind::Image || block.kind == vyasa_core::BlockKind::Cover
        {
            if let Some(src) = crate::renderer::blocks::media_src_of(&block.attrs) {
                return Some(src);
            }
        }
        if let Some(found) = first_image(&block.children) {
            return Some(found);
        }
    }
    None
}

/// Strips inline HTML tags while keeping non-tag `<` characters intact,
/// converts `<br>` tags to spaces, decodes standard entities (`&amp;` last),
/// and collapses runs of whitespace to single spaces.
#[must_use]
pub fn strip_inline_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut i = 0;
    let bytes = html.as_bytes();
    let mut no_more_comments = false;
    // Lazily tracks `(byte_index, quote_state)` pairs known to reach EOF without
    // an unquoted `>`, so repeated unclosed `<tag` runs stay O(n) overall.
    let mut failed_scans: Vec<u8> = Vec::new();
    while let Some(rel) = html[i..].find('<') {
        let lt = i + rel;
        out.push_str(&html[i..lt]);
        if !no_more_comments && html[lt..].starts_with("<!--") {
            if let Some(end) = html[lt + 4..].find("-->") {
                i = lt + 4 + end + 3;
                continue;
            }
            no_more_comments = true;
        }
        let Some((end, name)) = scan_html_tag(bytes, lt, &mut failed_scans) else {
            out.push('<');
            i = lt + 1;
            continue;
        };
        if name.eq_ignore_ascii_case("br") {
            out.push(' ');
        }
        i = end;
    }
    out.push_str(&html[i..]);
    decode_inline_entities(&out)
}

fn quote_bit(quote: Option<u8>) -> u8 {
    match quote {
        None => 1,
        Some(b'"') => 2,
        Some(_) => 4,
    }
}

fn mark_failed_scan(bytes: &[u8], start: usize, end: usize, failed: &mut Vec<u8>) {
    if start >= end {
        return;
    }
    if failed.is_empty() {
        failed.resize(bytes.len(), 0);
    }
    let mut quote: Option<u8> = None;
    for pos in start..end {
        failed[pos] |= quote_bit(quote);
        let b = bytes[pos];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        }
    }
}

/// Scans an HTML tag, declaration (`<!`), or processing instruction (`<?`)
/// starting at `bytes[lt] == b'<'`, respecting single- and double-quoted
/// attribute values. Returns `(index_after_gt, tag_name)`.
fn scan_html_tag<'a>(bytes: &'a [u8], lt: usize, failed: &mut Vec<u8>) -> Option<(usize, &'a str)> {
    let mut pos = lt + 1;
    let first = *bytes.get(pos)?;
    let name = if matches!(first, b'!' | b'?') {
        pos += 1;
        ""
    } else {
        if first == b'/' {
            pos += 1;
        }
        let name_start = pos;
        if !bytes.get(pos).is_some_and(u8::is_ascii_alphabetic) {
            return None;
        }
        while bytes
            .get(pos)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b':')
        {
            pos += 1;
        }
        std::str::from_utf8(&bytes[name_start..pos]).ok()?
    };
    let start = pos;
    let mut quote: Option<u8> = None;
    while let Some(&b) = bytes.get(pos) {
        if !failed.is_empty() && (failed[pos] & quote_bit(quote)) != 0 {
            mark_failed_scan(bytes, start, pos, failed);
            return None;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some((pos + 1, name));
        }
        pos += 1;
    }
    mark_failed_scan(bytes, start, pos, failed);
    None
}

fn decode_inline_entities(text: &str) -> String {
    // Decode `&amp;` last so double-encoded `&amp;lt;` becomes `&lt;`, not `<`.
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// The readable prose of a block document, for excerpts and meta
/// descriptions. Structure and markup are dropped; block text is joined
/// with spaces in document order. A timed block is read whatever the time:
/// give public outputs the result of [`blocks_open_now`].
#[must_use]
pub fn blocks_to_text(blocks: &[vyasa_core::block::Block]) -> String {
    fn walk(blocks: &[vyasa_core::block::Block], out: &mut String) {
        for block in blocks {
            for field in ["text", "caption", "code"] {
                let raw = plain_text(block.attrs.get(field));
                let text = if field == "code" {
                    raw.trim().to_owned()
                } else {
                    strip_inline_html(&raw)
                };
                if !text.is_empty() {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(&text);
                }
            }
            walk(&block.children, out);
        }
    }
    let mut out = String::new();
    walk(blocks, &mut out);
    out
}

/// Conservative allowlist for visitor-authored comment bodies.
#[must_use]
pub fn sanitize_comment_html(html: &str) -> String {
    ammonia::Builder::default()
        .tags(set(["p", "br", "strong", "em", "code", "a"]))
        .tag_attributes(HashMap::from([("a", set(["href", "title"]))]))
        .url_relative(ammonia::UrlRelative::PassThrough)
        .link_rel(Some("noopener noreferrer nofollow"))
        .clean(html)
        .to_string()
}

/// A rich-text field as a reader gets it, normalised by the same allowlist the
/// renderer uses: `raw` for the raw-HTML block, otherwise the inline one.
#[must_use]
pub fn shown_html(html: &str, raw: bool) -> String {
    if raw {
        sanitize_raw_html(html)
    } else {
        sanitize_inline_html(html)
    }
}

/// Ammonia allowlist for inline rich text inside paragraph/quote/caption.
///
/// The tag set is `vyasa_core::block::INLINE_TAGS` so the editor, the
/// validator and the renderer cannot drift apart.
pub(crate) fn sanitize_inline_html(html: &str) -> String {
    ammonia::Builder::default()
        .tags(vyasa_core::block::INLINE_TAGS.iter().copied().collect())
        .tag_attributes(HashMap::from([("a", set(["href", "title"]))]))
        .url_relative(ammonia::UrlRelative::PassThrough)
        .link_rel(Some("noopener noreferrer"))
        .clean(html)
        .to_string()
}

/// Ammonia allowlist for the raw-HTML block escape hatch.
pub(crate) fn sanitize_raw_html(html: &str) -> String {
    ammonia::Builder::default()
        .tags(set([
            "a",
            "p",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "ul",
            "ol",
            "li",
            "blockquote",
            "pre",
            "code",
            "strong",
            "em",
            "b",
            "i",
            "u",
            "s",
            "br",
            "hr",
            "span",
            "div",
            "img",
            "figure",
            "figcaption",
            "table",
            "caption",
            "thead",
            "tbody",
            "tfoot",
            "sub",
            "sup",
            "del",
            "ins",
            "mark",
            "tr",
            "th",
            "td",
        ]))
        .tag_attributes(HashMap::from([
            ("a", set(["href", "title"])),
            ("img", set(["src", "alt", "title", "width", "height"])),
            ("td", set(["colspan", "rowspan"])),
            ("th", set(["colspan", "rowspan"])),
        ]))
        .url_relative(ammonia::UrlRelative::PassThrough)
        .link_rel(Some("noopener noreferrer"))
        .clean(html)
        .to_string()
}

#[cfg(test)]
mod tests {
    use vyasa_core::block::{Block, BlockKind};

    use super::{blocks_to_text, sanitize_raw_html};

    #[test]
    fn raw_html_keeps_the_shape_of_a_merged_table() {
        let html = "<table><caption>C</caption><tbody><tr><td colspan=\"2\">A</td>\
                    <th rowspan=\"2\" onclick=\"x()\">B</th></tr></tbody></table>";
        assert_eq!(
            sanitize_raw_html(html),
            "<table><caption>C</caption><tbody><tr><td colspan=\"2\">A</td>\
             <th rowspan=\"2\">B</th></tr></tbody></table>"
        );
    }

    #[test]
    fn blocks_to_text_strips_inline_markup_and_keeps_code_blocks_intact() {
        let blocks = vec![
            Block::new(
                BlockKind::Paragraph,
                serde_json::json!({
                    "text": "One agent (<code>setu-agent.service</code>) &amp; <em>more</em><br>on `nodes`."
                }),
            ),
            Block::new(
                BlockKind::Image,
                serde_json::json!({
                    "caption": "Run <a href=\"/docs\"><code>x</code></a>"
                }),
            ),
            Block::new(
                BlockKind::Code,
                serde_json::json!({
                    "code": "let v: Vec<i32> = vec![];"
                }),
            ),
        ];
        assert_eq!(
            blocks_to_text(&blocks),
            "One agent (setu-agent.service) & more on `nodes`. Run x let v: Vec<i32> = vec![];"
        );
    }

    #[test]
    fn strip_inline_html_preserves_literal_angle_brackets_and_quoted_attrs() {
        use super::strip_inline_html;

        assert_eq!(strip_inline_html("a < b"), "a < b");
        assert_eq!(strip_inline_html("1<2"), "1<2");
        assert_eq!(strip_inline_html("trailing <"), "trailing <");
        assert_eq!(
            strip_inline_html("Use x < 5 and y > 2"),
            "Use x < 5 and y > 2"
        );
        assert_eq!(
            strip_inline_html(r#"<a href="/docs" title="a > b">link</a>"#),
            "link"
        );
        assert_eq!(strip_inline_html("a<b"), "a<b");
        assert_eq!(strip_inline_html("a<!-- c -->b"), "ab");
        assert_eq!(strip_inline_html("<!DOCTYPE html>hi<?pi?>"), "hi");
        // A failed unclosed quote on an earlier `<a` must still let a later `<b >`
        // scan cleanly in its own unquoted state.
        assert_eq!(
            strip_inline_html(r#"<a title="x <b >c"#),
            r#"<a title="x c"#
        );
    }

    #[test]
    fn strip_inline_html_handles_many_unclosed_tags_in_linear_time() {
        use std::time::{Duration, Instant};

        use super::strip_inline_html;

        let unclosed = "<a".repeat(100_000);
        let t0 = Instant::now();
        let out = strip_inline_html(&unclosed);
        assert_eq!(out, unclosed);
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "100k `<a` took {:?}",
            t0.elapsed()
        );

        let toggling = "<a x=\" <b x=\" ".repeat(25_000);
        let t1 = Instant::now();
        let out_toggling = strip_inline_html(&toggling);
        assert_eq!(out_toggling, toggling.trim());
        assert!(
            t1.elapsed() < Duration::from_secs(1),
            "toggling quotes took {:?}",
            t1.elapsed()
        );

        let unclosed_comments = "<!-- ".repeat(50_000);
        let t2 = Instant::now();
        let out_comments = strip_inline_html(&unclosed_comments);
        assert_eq!(out_comments, unclosed_comments.trim());
        assert!(
            t2.elapsed() < Duration::from_secs(1),
            "unclosed comments took {:?}",
            t2.elapsed()
        );
    }
}
