//! What is left for a person: old addresses and shortcodes.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::html::decode;
use crate::block::{Block, BlockKind};

/// Where the old site's addresses lead now.
#[derive(Clone, Debug, Default)]
pub struct Addresses {
    /// The old site's address, for example `https://old.example`.
    pub old_site: Option<String>,
    /// Exact old address to new path.
    pub map: BTreeMap<String, String>,
    /// Old addresses whose new page is not published. Their links stay.
    pub unpublished: BTreeSet<String>,
}

impl Addresses {
    fn on_old_site(&self, address: &str) -> bool {
        let without_scheme = |a: &str| a.split_once("://").map_or(a, |(_, rest)| rest).to_string();
        let Some(site) = &self.old_site else {
            return false;
        };
        let site = without_scheme(site.trim_end_matches('/'));
        address.contains("://")
            && without_scheme(address)
                .strip_prefix(&site)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?', '#']))
    }

    /// Point the block and its children at the new paths. Returns what to say
    /// about the old addresses that stay.
    pub(super) fn rewrite(&self, block: &mut Block) -> Vec<String> {
        let mut missing = Vec::new();
        visit_block(block, &mut |address| {
            let found = self.map.get(address).cloned();
            if self.unpublished.contains(address) {
                missing.push(format!(
                    "old address whose new page is not published: {address}"
                ));
            } else if found.is_none() && self.on_old_site(address) {
                missing.push(format!("old address without a new one: {address}"));
            }
            found
        });
        missing
    }
}

/// The addresses the blocks link to, in post order.
#[must_use]
pub fn links(blocks: &[Block]) -> Vec<String> {
    let mut found = Vec::new();
    for block in blocks {
        visit_block(&mut block.clone(), &mut |address| {
            found.push(address.to_string());
            None
        });
    }
    found
}

/// Called with each linked address; what it returns takes the address's place.
type Visit<'a> = dyn FnMut(&str) -> Option<String> + 'a;

fn visit_html(html: &str, visit: &mut Visit<'_>) -> String {
    const HREF: &str = "href=\"";
    let mut out = String::new();
    let mut rest = html;
    while let Some(at) = rest.find(HREF) {
        out.push_str(&rest[..at + HREF.len()]);
        rest = &rest[at + HREF.len()..];
        let Some(end) = rest.find('"') else { break };
        match visit(&decode(&rest[..end])) {
            Some(new) => out.push_str(&new.replace('&', "&amp;").replace('"', "&quot;")),
            None => out.push_str(&rest[..end]),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn visit_value(key: &str, value: &mut Value, visit: &mut Visit<'_>) {
    match value {
        Value::String(text) if key == "href" => {
            if let Some(new) = visit(text) {
                *text = new;
            }
        }
        Value::String(text) if text.contains("href=\"") => {
            *text = visit_html(text, visit);
        }
        Value::Array(items) => {
            for item in items {
                visit_value(key, item, visit);
            }
        }
        Value::Object(fields) => {
            for (key, item) in fields {
                visit_value(key, item, visit);
            }
        }
        _ => {}
    }
}

fn visit_block(block: &mut Block, visit: &mut Visit<'_>) {
    // Code is shown as written.
    if block.kind != BlockKind::Code {
        visit_value("", &mut block.attrs, visit);
        for child in &mut block.children {
            visit_block(child, visit);
        }
    }
}

/// Shortcodes that take no attributes and close nothing.
const BARE: [&str; 4] = ["gallery", "contact-form", "contact-form-7", "playlist"];

/// The first thing in `text` that reads as a shortcode: `[name a="b"]`,
/// `[/name]` or a known bare one. `[1]` and `[sic]` are prose.
fn in_text(text: &str) -> Option<&str> {
    text.match_indices('[').find_map(|(at, _)| {
        let rest = &text[at + 1..];
        let inside = &rest[..rest.find(']')?];
        let body = inside.strip_prefix('/').unwrap_or(inside);
        let name: String = body
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return None;
        }
        let attributes = &body[name.len()..];
        let is_shortcode = BARE.contains(&name.as_str())
            || inside.starts_with('/') && attributes.is_empty()
            || attributes.starts_with(char::is_whitespace) && attributes.contains('=');
        is_shortcode.then(|| &text[at..at + inside.len() + 2])
    })
}

fn in_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            // Inline code is content.
            let mut text = text.as_str();
            let mut shown = String::new();
            while let Some((before, after)) = text.split_once("<code>") {
                shown.push_str(before);
                text = after.split_once("</code>").map_or("", |(_, rest)| rest);
            }
            shown.push_str(text);
            in_text(&shown).map(str::to_string)
        }
        Value::Array(items) => items.iter().find_map(in_value),
        Value::Object(fields) => fields.values().find_map(in_value),
        _ => None,
    }
}

/// The first shortcode still standing in the block or its children.
pub(super) fn shortcode_left(block: &Block) -> Option<String> {
    if matches!(block.kind, BlockKind::Code | BlockKind::Html) {
        return None;
    }
    in_value(&block.attrs).or_else(|| block.children.iter().find_map(shortcode_left))
}
