//! Page body HTML: the flattened blocks rendered by Vyasa's own block renderer (`vyasa-themes`), so a bundled page
//! is the same HTML a site renders for the same blocks. Only the body: never a theme layout.
//!
//! The renderer reads the clock for a `timed` block (it shows only inside its window), so the same source would give
//! different bytes at different times. A bundle must not depend on the time: a `timed` block fails the build.
//! A plugin block left after flattening has no HTML without its plugin, so it fails the build too.

use serde_json::Value;
use vyasa_core::{Block, BlockKind};
use vyasa_themes::renderer::blocks::{render_blocks_with_options, toc_from_blocks, RenderOptions};

/// A page's body HTML and its headings (`level`, `anchor`, `text`), in the renderer's own anchor numbering.
pub struct Rendered {
    /// The body HTML.
    pub html: String,
    /// The headings, level 2 to 6, in document order.
    pub toc: Vec<Value>,
}

/// Finds a block the bundle cannot hold, at any depth: its path of kinds, for the error.
fn refused(blocks: &[Block], trail: &str) -> Option<String> {
    blocks.iter().find_map(|b| {
        let name = b.plugin_kind.as_deref().unwrap_or(b.kind.as_str());
        let here = if trail.is_empty() {
            name.to_owned()
        } else {
            format!("{trail} > {name}")
        };
        match b.kind {
            BlockKind::Timed => Some(format!(
                "{here}: a timed block depends on the time of the build"
            )),
            BlockKind::Plugin => Some(format!("{here}: a plugin block has no HTML in a bundle")),
            _ => refused(&b.children, &here),
        }
    })
}

/// Renders flattened block JSON to body HTML and its contents list.
///
/// # Errors
/// A block that does not parse, a `timed` or plugin block, or a block the renderer refuses.
pub fn render(blocks: &[Value]) -> Result<Rendered, String> {
    let blocks: Vec<Block> = blocks
        .iter()
        .map(|b| serde_json::from_value(b.clone()).map_err(|e| format!("block: {e}")))
        .collect::<Result<_, _>>()?;
    if let Some(why) = refused(&blocks, "") {
        return Err(why);
    }
    let html = render_blocks_with_options(
        &blocks,
        RenderOptions {
            heading_slug_ids: true,
        },
    )
    .map_err(|e| e.to_string())?;
    let toc = toc_from_blocks(&blocks)
        .into_iter()
        .map(|t| serde_json::json!({ "level": t.level, "anchor": t.anchor, "text": t.text }))
        .collect();
    Ok(Rendered { html, toc })
}

#[cfg(test)]
mod tests {
    use super::render;
    use serde_json::json;

    #[test]
    fn renders_core_blocks() {
        let html =
            render(&[json!({ "kind": "paragraph", "attrs": { "text": "Hello" }, "children": [] })]);
        assert!(html.is_ok_and(|h| h.html.contains("Hello") && h.toc.is_empty()));
    }

    #[test]
    fn lists_headings_with_the_renderer_anchors() {
        let h = |t: &str| json!({ "kind": "heading", "attrs": { "level": 2, "text": t }, "children": [] });
        let r = render(&[h("One"), h("Two")])
            .map(|r| r.toc)
            .unwrap_or_default();
        assert_eq!(r.len(), 2);
        assert_eq!(
            (r[1]["anchor"].as_str(), r[1]["text"].as_str()),
            (Some("#vy-h-2"), Some("Two"))
        );
    }

    #[test]
    fn refuses_a_nested_timed_block() {
        let timed = json!({ "kind": "timed", "attrs": { "until": "2030-01-01T00:00:00Z" }, "children": [] });
        let callout =
            json!({ "kind": "callout", "attrs": { "tone": "info" }, "children": [timed] });
        let err = render(&[callout]).map(|r| r.html).err().unwrap_or_default();
        assert!(err.starts_with("callout > timed:"), "{err}");
    }

    #[test]
    fn refuses_a_plugin_block() {
        let err = render(&[json!({ "kind": "docs/tabs", "attrs": {}, "children": [] })])
            .map(|r| r.html)
            .err()
            .unwrap_or_default();
        assert!(err.starts_with("docs/tabs:"), "{err}");
    }

    #[test]
    fn duplicate_headings_and_in_page_slug_links_resolve_through_docs_policy() {
        let rendered = render(&[
            json!({ "kind": "heading", "attrs": { "level": 2, "text": "Setup" }, "children": [] }),
            json!({ "kind": "heading", "attrs": { "level": 2, "text": "Setup" }, "children": [] }),
            json!({ "kind": "heading", "attrs": { "level": 2, "text": "Cafe\u{0301}" }, "children": [] }),
            json!({
                "kind": "paragraph",
                "attrs": { "text": "<a href=\"#setup\">one</a> <a href=\"#setup-1\">two</a>" },
                "children": []
            }),
        ])
        .expect("renders");
        let sanitized = vyasa_themes::sanitize_docs_html(&rendered.html);
        assert_eq!(vyasa_themes::sanitize_docs_html(&sanitized), sanitized);
        for needle in [
            "id=\"setup\"",
            "id=\"setup-1\"",
            "id=\"cafe\u{0301}\"",
            "id=\"vy-h-1\"",
            "id=\"vy-h-2\"",
            "id=\"vy-h-3\"",
            "href=\"#setup\"",
            "href=\"#setup-1\"",
        ] {
            assert!(sanitized.contains(needle), "missing {needle}: {sanitized}");
        }
    }
}
