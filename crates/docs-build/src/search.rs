//! The search corpus: `search/docs.jsonl`, one JSON line per page, sorted by path.
//!
//! The bundle ships the documents, not a Tantivy index: segment files carry random ids (an index is not
//! byte-deterministic) and an index would tie old bundles to one Tantivy version. Vyasa indexes the corpus when it
//! unpacks a bundle.

use serde_json::{json, Value};

/// One page's search document.
pub struct Doc {
    /// Below the version root; empty for the root.
    pub path: String,
    /// The page's address on the site.
    pub url: String,
    /// The page title.
    pub title: String,
    /// The page's headings, in order (the `text` of each toc entry).
    pub headings: Vec<String>,
    /// The words of the rendered body.
    pub body: String,
}

impl Doc {
    /// A document from a page's rendered HTML and its table of contents.
    #[must_use]
    pub fn new(path: &str, url: &str, title: &str, html: &str, toc: &[Value]) -> Self {
        Self {
            path: path.to_owned(),
            url: url.to_owned(),
            title: title.to_owned(),
            headings: toc
                .iter()
                .filter_map(|t| t["text"].as_str().map(str::to_owned))
                .collect(),
            body: text_of(html),
        }
    }
}

/// The corpus file: documents sorted by path, one compact JSON object per line.
///
/// # Errors
/// A document that does not serialize.
pub fn corpus(mut docs: Vec<Doc>) -> Result<String, String> {
    docs.sort_by(|a, b| a.path.cmp(&b.path));
    let mut out = String::new();
    for d in docs {
        let line = json!({ "id": d.path, "url": d.url, "title": d.title, "headings": d.headings, "body": d.body });
        out.push_str(&serde_json::to_string(&line).map_err(|e| e.to_string())?);
        out.push('\n');
    }
    Ok(out)
}

/// The text of an HTML fragment: tags dropped, the five entities the renderer writes decoded, runs of white space
/// folded to one space. `<script>` and `<style>` content is left out.
#[must_use]
pub fn text_of(html: &str) -> String {
    let mut text = String::with_capacity(html.len() / 2);
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        text.push_str(&rest[..lt]);
        let tag = &rest[lt..];
        let Some(gt) = tag.find('>') else {
            rest = "";
            break;
        };
        let name = tag[1..gt]
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        rest = &tag[gt + 1..];
        if name == "script" || name == "style" {
            let close = format!("</{name}");
            rest = rest
                .to_ascii_lowercase()
                .find(&close)
                .map_or("", |i| &rest[i..]);
            continue;
        }
        // A tag separates words: `<p>a</p><p>b</p>` is "a b".
        text.push(' ');
    }
    text.push_str(rest);
    let text = text
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&amp;", "&");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_drops_tags_and_scripts_and_decodes_entities() {
        let html = "<h2 id=\"vy-h-1\">Install</h2><p>Run <code>a &amp;&amp; b</code>.</p><script>x()</script><p>c&lt;d</p>";
        assert_eq!(text_of(html), "Install Run a && b . c<d");
    }

    #[test]
    fn corpus_is_sorted_one_line_per_page() {
        let toc = [json!({ "level": 2, "anchor": "#vy-h-1", "text": "Steps" })];
        let docs = vec![
            Doc::new("b", "/docs/e/1/b", "B", "<p>two</p>", &[]),
            Doc::new("", "/docs/e/1", "Root", "<h2>Steps</h2><p>one</p>", &toc),
        ];
        let c = corpus(docs).unwrap_or_default();
        let lines: Vec<&str> = c.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("{\"id\":\"\""), "{c}");
        assert!(lines[0].contains("\"headings\":[\"Steps\"]"), "{c}");
        assert!(lines[1].contains("\"body\":\"two\""), "{c}");
    }
}
