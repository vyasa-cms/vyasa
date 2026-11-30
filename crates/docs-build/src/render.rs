//! Page body HTML: the flattened blocks rendered by Vyasa's own block renderer (`vyasa-themes`), so a bundled page
//! is the same HTML a site renders for the same blocks. Only the body: never a theme layout.
//!
//! The renderer reads the clock for a `timed` block (it shows only inside its window), so the same source would give
//! different bytes at different times. A bundle must not depend on the time: a `timed` block fails the build.
//! A plugin block left after flattening has no HTML without its plugin, so it fails the build too.

use serde_json::Value;
use vyasa_core::{Block, BlockKind};
use vyasa_themes::renderer::blocks::render_blocks;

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

/// Renders flattened block JSON to body HTML.
///
/// # Errors
/// A block that does not parse, a `timed` or plugin block, or a block the renderer refuses.
pub fn render(blocks: &[Value]) -> Result<String, String> {
    let blocks: Vec<Block> = blocks
        .iter()
        .map(|b| serde_json::from_value(b.clone()).map_err(|e| format!("block: {e}")))
        .collect::<Result<_, _>>()?;
    if let Some(why) = refused(&blocks, "") {
        return Err(why);
    }
    render_blocks(&blocks).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::render;
    use serde_json::json;

    #[test]
    fn renders_core_blocks() {
        let html = render(&[json!({ "kind": "paragraph", "attrs": { "text": "Hello" }, "children": [] })]);
        assert!(html.is_ok_and(|h| h.contains("Hello")));
    }

    #[test]
    fn refuses_a_nested_timed_block() {
        let timed = json!({ "kind": "timed", "attrs": { "until": "2030-01-01T00:00:00Z" }, "children": [] });
        let callout = json!({ "kind": "callout", "attrs": { "tone": "info" }, "children": [timed] });
        let err = render(&[callout]).err().unwrap_or_default();
        assert!(err.starts_with("callout > timed:"), "{err}");
    }

    #[test]
    fn refuses_a_plugin_block() {
        let err = render(&[json!({ "kind": "docs/tabs", "attrs": {}, "children": [] })])
            .err()
            .unwrap_or_default();
        assert!(err.starts_with("docs/tabs:"), "{err}");
    }
}
