//! The text of a rendered docs page, with its paragraphs kept apart.

use vyasa_themes::strip_inline_html;

/// Elements that start and end a block of text. Any other tag is inline.
const BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "th",
    "thead",
    "tr",
    "ul",
];

/// Elements whose content is not text of the page.
const UNREAD: &[&str] = &["script", "style", "template"];

/// The text of `html`: one paragraph per block, separated by an empty line.
/// The lines of a `<pre>` stay lines; comments and scripts are left out.
pub fn of_html(html: &str) -> String {
    let mut out = Vec::new();
    let mut block = String::new();
    let mut in_pre = false;
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        block.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        let end = tag_end(rest);
        let (tag, after) = rest.split_at(end);
        rest = after;
        let closing = tag.starts_with("</");
        let name = tag
            .trim_start_matches(['<', '/'])
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !closing && UNREAD.contains(&name.as_str()) {
            rest = after_close(rest, &name);
        } else if BLOCKS.contains(&name.as_str()) {
            finish(&mut out, &mut block, in_pre);
            if name == "pre" {
                in_pre = !closing;
            }
        } else if in_pre && name == "br" {
            block.push('\n');
        } else {
            block.push_str(tag);
        }
    }
    block.push_str(rest);
    finish(&mut out, &mut block, in_pre);
    out.join("\n\n")
}

/// Where the tag that `s` starts with ends; a `>` inside a quoted value does not end it.
fn tag_end(s: &str) -> usize {
    let mut quote = None;
    for (i, c) in s.char_indices() {
        match quote {
            Some(q) if c == q => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '>' => return i + 1,
            _ => {}
        }
    }
    s.len()
}

/// What follows the closing tag of `name`; nothing when it is never closed.
fn after_close<'a>(s: &'a str, name: &str) -> &'a str {
    let close = format!("</{name}");
    let Some(at) = s
        .as_bytes()
        .windows(close.len())
        .position(|w| w.eq_ignore_ascii_case(close.as_bytes()))
    else {
        return "";
    };
    &s[at + tag_end(&s[at..])..]
}

/// The white space a line of code starts with, also when a highlighter put
/// it inside tags.
fn indent_of(line: &str) -> String {
    let mut indent = String::new();
    let mut rest = line;
    loop {
        let body = rest.trim_start();
        indent.push_str(&rest[..rest.len() - body.len()]);
        let is_tag = body.starts_with('<')
            && body[1..].starts_with(|c: char| c == '/' || c.is_ascii_alphabetic());
        if !is_tag {
            return indent;
        }
        rest = &body[tag_end(body)..];
    }
}

fn finish(out: &mut Vec<String>, block: &mut String, pre: bool) {
    let text = if pre {
        // Line by line, so that folding white space leaves the lines; the indent is put back.
        block
            .lines()
            .map(|line| format!("{}{}", indent_of(line), strip_inline_html(line).trim()))
            .collect::<Vec<_>>()
            .join("\n")
            .trim_matches('\n')
            .trim_end()
            .to_owned()
    } else {
        strip_inline_html(block).trim().to_owned()
    };
    if !text.trim().is_empty() {
        out.push(text);
    }
    block.clear();
}

#[cfg(test)]
mod tests {
    use super::of_html;

    #[test]
    fn blocks_become_paragraphs_and_inline_tags_do_not_split_words() {
        let html =
            "<h2 id=\"a\">Install</h2><p>Run <code>a &amp;&amp; b</code> for the <b>w</b>hole.</p>\
                    <ul><li>one</li><li>two</li></ul>tail";
        assert_eq!(
            of_html(html),
            "Install\n\nRun a && b for the whole.\n\none\n\ntwo\n\ntail"
        );
    }

    #[test]
    fn code_keeps_its_lines_and_indent() {
        let html = "<pre><code><span class=\"k\">fn</span> a() {\n    b(\"&lt;x&gt;\")\n}\n</code></pre><p>after</p>";
        assert_eq!(of_html(html), "fn a() {\n    b(\"<x>\")\n}\n\nafter");
    }

    #[test]
    fn an_indent_inside_highlighter_tags_is_kept() {
        let html = "<pre><code>a:\n<span class=\"w\">    </span><span>b:</span>\n<span>  <i>    c</i></span> d\n&lt; e</code></pre>";
        assert_eq!(of_html(html), "a:\n    b:\n      c d\n< e");
    }

    #[test]
    fn scripts_styles_and_comments_are_left_out() {
        let html = "<p>a<!-- <p>hid</p> > --></p><SCRIPT>if (a<b) x('<p>no</p>')</SCRIPT><style>p{}</style>\
                    <p title=\"x > y\">b</p><script>open";
        assert_eq!(of_html(html), "a\n\nb");
    }
}
