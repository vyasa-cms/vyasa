//! Feed text to plain text. A feed is written by strangers: its titles and
//! summaries carry markup, entities and sometimes characters that hide or
//! reorder text. What comes out is one line of plain text; whoever shows it
//! still escapes it.

/// Elements that sit inside a line, so removing their tags joins the text.
const INLINE: [&str; 22] = [
    "a", "abbr", "b", "bdi", "bdo", "cite", "code", "del", "em", "font", "i", "ins", "kbd", "mark",
    "q", "s", "small", "span", "strong", "sub", "sup", "u",
];

/// Every other element a feed's HTML may hold; its tags become a space.
const BLOCK: [&str; 50] = [
    "address",
    "article",
    "aside",
    "audio",
    "blockquote",
    "body",
    "br",
    "button",
    "caption",
    "center",
    "dd",
    "details",
    "div",
    "dl",
    "dt",
    "embed",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "img",
    "input",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "picture",
    "pre",
    "section",
    "source",
    "summary",
    "table",
    "tbody",
    "td",
    "th",
    "tr",
    "ul",
    "video",
];

/// Elements whose content is not text for a reader.
const HIDDEN: [&str; 5] = ["script", "style", "svg", "template", "noscript"];

/// `raw` as one line of plain text of at most `max` characters, the last of
/// them an ellipsis when something was cut.
pub(super) fn clean(raw: &str, max: usize) -> String {
    let text = decode_entities(&strip_tags(raw));
    let mut line = String::new();
    for word in text
        .chars()
        .filter(|c| !is_deceptive(*c))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
    {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max.saturating_sub(1)).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

/// Characters that show nothing but change what is read: direction controls,
/// zero-width spaces and the tag characters. The zero-width joiners stay,
/// because Indic scripts, Persian and emoji need them.
fn is_deceptive(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Removes HTML tags and comments, and the content of [`HIDDEN`] elements.
/// Only names HTML knows count as tags, so `Vec<T>` and `a < b` survive.
///
/// Every search either moves forward or ends the scan, so the work is linear
/// in the length of the text whatever it holds.
fn strip_tags(html: &str) -> String {
    // Same byte offsets as `html`: only ASCII letters change.
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut at = 0;
    while let Some(found) = html[at..].find('<') {
        let open = at + found;
        out.push_str(&html[at..open]);
        let rest = &lower[open + 1..];
        if rest.starts_with("!--") {
            let Some(end) = rest.find("-->") else {
                return out;
            };
            at = open + 1 + end + 3;
            continue;
        }
        let (name, closing) = tag_name(rest);
        let hidden = HIDDEN.contains(&name);
        if !hidden && !INLINE.contains(&name) && !BLOCK.contains(&name) {
            out.push('<');
            at = open + 1;
            continue;
        }
        let Some(end) = tag_end(rest) else {
            // A tag cut off by the feed's own shortening.
            return out;
        };
        at = open + 1 + end + 1;
        if !INLINE.contains(&name) {
            out.push(' ');
        }
        if hidden && !closing && !rest[..end].ends_with('/') {
            let Some(close) = end_tag(&lower[at..], name) else {
                return out;
            };
            at += close;
        }
    }
    out.push_str(&html[at..]);
    out
}

/// Where the first end tag of the element `name` starts in `text`. The name has
/// to end there: `</scriptx>` does not close a script.
fn end_tag(text: &str, name: &str) -> Option<usize> {
    let tag = format!("</{name}");
    text.match_indices(&tag)
        .map(|(at, _)| at)
        .find(|at| tag_name(&text[at + 1..]).0 == name)
}

/// Where the tag at the start of `rest` ends: its first `>` outside a quoted
/// attribute value. A quote only opens a value right after a `=`. A value that
/// never closes leaves the tag without an end, as a browser reads it.
fn tag_end(rest: &str) -> Option<usize> {
    let mut quote = None;
    let mut after_equals = false;
    for (at, byte) in rest.bytes().enumerate() {
        match (quote, byte) {
            (Some(open), _) => {
                if byte == open {
                    quote = None;
                }
            }
            (None, b'>') => return Some(at),
            (None, b'"' | b'\'') if after_equals => {
                quote = Some(byte);
                after_equals = false;
            }
            (None, b'=') => after_equals = true,
            (None, _) => after_equals &= byte.is_ascii_whitespace(),
        }
    }
    None
}

/// The element name after a `<`, and whether it is an end tag; the name is
/// empty when this is no tag.
fn tag_name(rest: &str) -> (&str, bool) {
    let (rest, closing) = match rest.strip_prefix('/') {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let ends_well = rest[end..]
        .chars()
        .next()
        .is_none_or(|c| c.is_whitespace() || matches!(c, '>' | '/'));
    (if ends_well { &rest[..end] } else { "" }, closing)
}

/// Decodes the entities feeds use, once: `&amp;lt;` becomes `&lt;`.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let end = rest
            .char_indices()
            .take(10)
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i);
        match end.and_then(|end| Some((entity(&rest[..end])?, end))) {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => out.push('&'),
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let code = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => number.parse(),
        };
        return char::from_u32(code.ok()?);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "hellip" => '…',
        "ndash" => '–',
        "mdash" => '—',
        "lsquo" => '‘',
        "rsquo" => '’',
        "ldquo" => '“',
        "rdquo" => '”',
        "laquo" => '«',
        "raquo" => '»',
        "bull" => '•',
        "middot" => '·',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "times" => '×',
        "deg" => '°',
        "eacute" => 'é',
        "euro" => '€',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn markup_goes_and_text_stays() {
        for (raw, want) in [
            ("Plain", "Plain"),
            ("  two\n\n lines\t", "two lines"),
            ("<p>One</p><p>Two <b>bo</b>ld</p>", "One Two bold"),
            ("a<br/>b", "a b"),
            ("<A HREF='x'>Link</A>", "Link"),
            ("<!-- <p>no</p> -->yes", "yes"),
            ("x<script>if (a < b) {}</script>y", "x y"),
            ("x<STYLE>p{}</style >y", "x y"),
            ("x<script>never closed", "x"),
            ("x<script>a</scriptx>b</script>y", "x y"),
            ("x<script>a</script-x>b</script\n>y", "x y"),
            ("x<script>a</scriptx>b", "x"),
            ("cut off <a href=\"http", "cut off"),
            // A `>` in a quoted value does not end the tag, a stray quote
            // does not open one.
            ("<img alt=\"a > b\" src=x>c", "c"),
            ("<a title = '\">' href=x>c</a>", "c"),
            ("<p it's>c", "c"),
            ("<a href=x'>c</a>", "c"),
            ("cut off <a title=\"a > b", "cut off"),
            // Not markup.
            ("Vec<T> and a < b", "Vec<T> and a < b"),
            ("$a<b$ holds", "$a<b$ holds"),
            ("1 << 3 <", "1 << 3 <"),
            // Entities, once.
            ("Q&amp;A &#8217; &#x2019; &hellip;", "Q&A ’ ’ …"),
            ("&amp;lt;b&amp;gt;", "&lt;b&gt;"),
            ("&lt;b&gt;", "<b>"),
            (
                "AT&T; R&D &#0; &#xD800; &unknown;",
                "AT&T; R&D &#xD800; &unknown;",
            ),
        ] {
            assert_eq!(clean(raw, 300), want, "{raw}");
        }
    }

    #[test]
    fn hidden_and_reordering_characters_go_but_joiners_stay() {
        assert_eq!(
            clean("a\u{202E}b\u{200B}c\u{2066}d\u{FEFF}\u{E0041}e", 300),
            "abcde"
        );
        assert_eq!(clean("a&#x202E;b", 300), "ab");
        assert_eq!(
            clean("क्\u{200D}ष می\u{200C}خواهم", 300),
            "क्\u{200D}ष می\u{200C}خواهم"
        );
        assert_eq!(clean("a\0b\u{7}c", 300), "a b c");
    }

    #[test]
    fn long_text_is_cut_by_characters() {
        assert_eq!(clean("ééééé", 5), "ééééé");
        assert_eq!(clean("éééééé", 5), "éééé…");
        assert_eq!(clean("abc def", 5), "abc…");
    }

    #[test]
    fn hostile_input_takes_linear_time() {
        let started = std::time::Instant::now();
        for piece in [
            "<",
            "<a",
            "<!--",
            "<script>",
            "<script></scriptx",
            "&",
            "&amp",
            "<a href='",
            "<a href='>",
            "<a href='x'>",
            "</",
        ] {
            let text = piece.repeat(2 * 1024 * 1024 / piece.len());
            let _ = clean(&text, 300);
        }
        // Quadratic work on two megabytes takes minutes.
        assert!(started.elapsed().as_secs() < 30);
    }
}
