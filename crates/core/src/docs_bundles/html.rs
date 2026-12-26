//! The attributes of the elements in a sanitized HTML fragment (a bundle's page and sidebar HTML).
//!
//! Sanitized HTML escapes every `<` of text as `&lt;`, so a `<` starts a tag, an end tag or a comment, never text.
//! [`attributes`] walks the start tags and returns each attribute value with its position; text, code examples and
//! comments are never read as attributes, even when they hold `href="…"` in quotes.

/// One attribute of a start tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr<'a> {
    /// Its name, as written.
    pub name: &'a str,
    /// Its value, without the quotes, not entity-decoded.
    pub value: &'a str,
    /// The byte offset of the value in the fragment.
    pub at: usize,
}

/// Every attribute with a value in the start tags of `html`, in document order. Values may be double-quoted,
/// single-quoted or unquoted.
#[must_use]
pub fn attributes(html: &str) -> Vec<Attr<'_>> {
    let b = html.as_bytes();
    let n = b.len();
    let skip_space = |mut i: usize| {
        while i < n && b[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = html[i..].find('<') {
        i += off + 1;
        if html[i..].starts_with("!--") {
            i = html[i..].find("-->").map_or(n, |e| i + e + 3);
            continue;
        }
        if !b.get(i).is_some_and(u8::is_ascii_alphabetic) {
            // An end tag, a declaration or a stray `<`: no attributes.
            continue;
        }
        while i < n && !b[i].is_ascii_whitespace() && b[i] != b'>' && b[i] != b'/' {
            i += 1;
        }
        loop {
            while i < n && (b[i].is_ascii_whitespace() || b[i] == b'/') {
                i += 1;
            }
            if i >= n {
                break;
            }
            if b[i] == b'>' {
                i += 1;
                break;
            }
            let name_at = i;
            while i < n && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
                i += 1;
            }
            let name = &html[name_at..i];
            i = skip_space(i);
            if b.get(i) != Some(&b'=') {
                continue;
            }
            i = skip_space(i + 1);
            let (start, end) = if let Some(&q @ (b'"' | b'\'')) = b.get(i) {
                let start = i + 1;
                let end = html[start..].find(char::from(q)).map_or(n, |e| start + e);
                i = (end + 1).min(n);
                (start, end)
            } else {
                let start = i;
                while i < n && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                    i += 1;
                }
                (start, i)
            };
            out.push(Attr {
                name,
                value: &html[start..end],
                at: start,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(html: &str) -> Vec<(&str, &str)> {
        attributes(html).iter().map(|a| (a.name, a.value)).collect()
    }

    #[test]
    fn start_tag_attributes_in_order_with_their_offsets() {
        let html = r#"<p class="x"><a href="/a?b=1&amp;c" data-p='d'>t</a><img src=/i.png alt="a > b"></p>"#;
        assert_eq!(
            pairs(html),
            vec![
                ("class", "x"),
                ("href", "/a?b=1&amp;c"),
                ("data-p", "d"),
                ("src", "/i.png"),
                ("alt", "a > b"),
            ]
        );
        for a in attributes(html) {
            assert_eq!(&html[a.at..a.at + a.value.len()], a.value);
        }
    }

    #[test]
    fn text_code_and_comments_are_not_attributes() {
        let html = concat!(
            r#"<p>Use "/docs/engine/0-3/guides" or href="/x".</p>"#,
            r#"<pre><code>&lt;img src="/docs/engine/0-3/_assets/example.png"&gt;</code></pre>"#,
            r#"<!-- <a href="/c"> --></p ><br/><input disabled>"#,
        );
        assert!(pairs(html).is_empty(), "{:?}", pairs(html));
    }

    #[test]
    fn a_cut_off_fragment_ends_cleanly() {
        assert_eq!(pairs(r#"<a href="/x"#), vec![("href", "/x")]);
        assert_eq!(pairs("<a href="), vec![("href", "")]);
        assert_eq!(pairs("<"), Vec::<(&str, &str)>::new());
        assert_eq!(pairs("<!-- open"), Vec::<(&str, &str)>::new());
    }
}
