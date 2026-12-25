//! Best-effort HTML → block-document conversion.
//!
//! Walks the source HTML with html5ever and emits core-registry-v1 blocks.
//! Text and inline elements gather into one paragraph until a block element
//! (or, in classic-editor content, a blank line) ends it; images and other
//! media found inside text become their own blocks. What the block registry
//! cannot say (a linked picture, a table with merged cells) stays as an
//! `html` block, and what is left out is reported as a warning so operators
//! know what needs manual review.

#![cfg(feature = "importer")]

use std::borrow::Cow;
use std::fmt::Write as _;

use super::rcdom::{Handle, NodeData, RcDom};
use html5ever::tendril::TendrilSink;
use vyasa_core::block::{Block, BlockKind};

/// Parses and converts `html` into a block document.
#[must_use]
pub fn convert(html: &str) -> (vyasa_core::BlockDocument, Vec<String>) {
    // `Parser` is a TendrilSink: feed the whole document with `.one`.
    let dom = html5ever::parse_document(RcDom::default(), html5ever::ParseOpts::default())
        .one(html.to_owned());
    let mut warnings = Vec::new();
    if limit_depth(&dom.document) {
        warnings.push("content nested too deeply was reduced to its text".to_owned());
    }
    // Block-editor content marks each block with a comment; without them it
    // is classic-editor content, where newlines break lines and paragraphs.
    let mut flow = Flow::new(!html.contains("<!-- wp:"), &mut warnings);
    flow.children(&dom.document);
    let doc = vyasa_core::BlockDocument {
        schema_version: 1,
        blocks: flow.finish(),
    };
    // The importer writes the document as it is; say now what the editor
    // would refuse at the first save.
    if let Err(e) = doc.validate() {
        warnings.push(format!("needs fixing before it can be saved again: {e}"));
    }
    (doc, warnings)
}

/// How deep the source may nest before the rest is read as plain text. The
/// walkers below recurse, and imported HTML is not trusted.
const MAX_NESTING: usize = 128;

/// Flattens everything below [`MAX_NESTING`] to its text, without recursion.
/// Returns whether anything was flattened.
fn limit_depth(root: &Handle) -> bool {
    let mut cut = false;
    let mut stack = vec![(root.clone(), 0)];
    while let Some((node, depth)) = stack.pop() {
        if depth < MAX_NESTING {
            stack.extend(
                node.children
                    .borrow()
                    .iter()
                    .map(|c| (c.clone(), depth + 1)),
            );
            continue;
        }
        if node.children.borrow().iter().all(|c| tag_of(c).is_none()) {
            continue;
        }
        // Children are moved out rather than cloned: dropping a node empties
        // every node still listed under it.
        let mut rest: Vec<Handle> = node.children.borrow_mut().drain(..).rev().collect();
        let mut texts = Vec::new();
        while let Some(n) = rest.pop() {
            if matches!(n.data, NodeData::Text { .. }) {
                texts.push(n);
            } else if !matches!(tag_of(&n).as_deref(), Some("script" | "style")) {
                rest.extend(n.children.borrow_mut().drain(..).rev());
            }
        }
        *node.children.borrow_mut() = texts;
        cut = true;
    }
    cut
}

/// Elements that end the running paragraph and hold further content.
const CONTAINERS: &[&str] = &[
    "address", "article", "aside", "center", "dd", "details", "dir", "div", "dl", "dt", "fieldset",
    "footer", "form", "header", "main", "menu", "nav", "section", "summary",
];

/// The blocks gathered from one stretch of the source.
struct Flow<'w> {
    out: Vec<Block>,
    /// Inline HTML of the paragraph being gathered.
    run: String,
    /// Inline elements open around the current position: tag, opening tag.
    open: Vec<(String, String)>,
    /// Whether newlines in text mean anything (classic-editor content).
    classic: bool,
    /// Whether a `<br>` element was the last thing written; the newline
    /// after it in the source is the same break.
    after_br: bool,
    warnings: &'w mut Vec<String>,
}

impl<'w> Flow<'w> {
    fn new(classic: bool, warnings: &'w mut Vec<String>) -> Self {
        Self {
            out: Vec::new(),
            run: String::new(),
            open: Vec::new(),
            classic,
            after_br: false,
            warnings,
        }
    }

    fn finish(mut self) -> Vec<Block> {
        self.flush();
        self.out
    }

    /// Converts the children of `handle` apart from the running paragraph.
    fn sub(&mut self, handle: &Handle) -> Vec<Block> {
        let mut flow = Flow::new(false, self.warnings);
        flow.children(handle);
        flow.finish()
    }

    /// The content of `handle` as one inline string; blocks found in it
    /// (images, nested structure) are returned beside it.
    fn inline_of(&mut self, handle: &Handle) -> (String, Vec<Block>) {
        let mut texts = Vec::new();
        let mut rest = Vec::new();
        for b in self.sub(handle) {
            match b.kind {
                BlockKind::Paragraph | BlockKind::Heading => texts.push(attr_str(&b, "text")),
                _ => rest.push(b),
            }
        }
        (texts.join("<br><br>"), rest)
    }

    /// Ends the running paragraph, keeping the open inline elements open
    /// for whatever follows.
    fn flush(&mut self) {
        let mut text = std::mem::take(&mut self.run);
        for (tag, _) in self.open.iter().rev() {
            let _ = write!(text, "</{tag}>");
        }
        for (_, start) in &self.open {
            self.run.push_str(start);
        }
        let text = trim_breaks(&text);
        if has_text(text) {
            self.out
                .push(block("paragraph", serde_json::json!({ "text": text })));
        }
    }

    fn push(&mut self, b: Block) {
        self.flush();
        self.out.push(b);
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }

    fn children(&mut self, handle: &Handle) {
        for child in handle.children.borrow().iter() {
            self.node(child);
        }
    }

    fn text(&mut self, text: &str) {
        if !self.classic {
            self.run.push_str(&esc(text));
            return;
        }
        let text = text.replace("\r\n", "\n");
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 && !std::mem::take(&mut self.after_br) {
                // A second newline with nothing but space since the first
                // is a blank line.
                let before = self.run.trim_end_matches([' ', '\t']);
                if before.ends_with("<br>") {
                    self.run.truncate(before.len() - "<br>".len());
                    self.flush();
                } else if has_text(before) {
                    self.run.push_str("<br>");
                }
            }
            if !line.trim().is_empty() {
                self.after_br = false;
            }
            self.run.push_str(&esc(line));
        }
    }

    fn node(&mut self, handle: &Handle) {
        let tag = match &handle.data {
            NodeData::Text { contents } => {
                let text = contents.borrow().to_string();
                self.text(&text);
                return;
            }
            NodeData::Element { name, .. } => name.local.to_string(),
            NodeData::Document => {
                self.children(handle);
                return;
            }
            _ => return,
        };
        match tag.as_str() {
            "p" => {
                self.flush();
                let classic = std::mem::replace(&mut self.classic, false);
                self.children(handle);
                self.flush();
                self.classic = classic;
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => self.heading(handle, &tag),
            "ul" | "ol" => self.list(handle, tag == "ol"),
            "blockquote" => self.quote(handle),
            "pre" => self.code(handle),
            "figure" => self.figure(handle),
            "img" => self.image(handle),
            "a" => self.link(handle),
            "br" => {
                self.run.push_str("<br>");
                self.after_br = true;
            }
            "hr" => self.push(block("separator", serde_json::json!({}))),
            "video" | "audio" => {
                self.player(handle, &tag);
                self.fallback_links(handle);
            }
            "iframe" => self.iframe(handle),
            "table" => self.table(handle, None),
            "script" | "style" | "noscript" | "template" => {
                self.warn(format!("<{tag}> dropped"));
            }
            "html" | "head" | "body" => self.children(handle),
            "div" if has_class(handle, "wp-block-buttons") => self.buttons(handle),
            "div" if has_class(handle, "gallery") => self.gallery(handle),
            t if CONTAINERS.contains(&t) => {
                self.flush();
                self.children(handle);
                self.flush();
            }
            "object" | "embed" | "svg" | "canvas" | "math" | "input" | "select" | "textarea" => {
                self.warn(format!("<{tag}> handled generically"));
                self.children(handle);
            }
            t if vyasa_core::block::INLINE_TAGS.contains(&t) => {
                self.wrap(handle, &tag, format!("<{tag}>"));
            }
            // Any other element (span, font, abbr, …) keeps only its content.
            _ => self.children(handle),
        }
    }

    /// Writes an inline element around its content.
    fn wrap(&mut self, handle: &Handle, tag: &str, start: String) {
        self.run.push_str(&start);
        self.open.push((tag.to_owned(), start));
        self.children(handle);
        if let Some((tag, start)) = self.open.pop() {
            // Nothing since the element was (re)opened: leave no empty pair.
            if self.run.ends_with(&start) {
                self.run.truncate(self.run.len() - start.len());
            } else {
                let _ = write!(self.run, "</{tag}>");
            }
        }
    }

    fn link(&mut self, handle: &Handle) {
        let href = attr(handle, "href").filter(|h| !is_script_url(h));
        // A button block has a label and no picture: a picture alone takes the
        // picture path below, and one beside the words follows the button.
        if has_class(handle, "wp-block-button__link") && only_image(handle).is_none() {
            if let Some(href) = href.as_deref().filter(|h| is_link_url(h)) {
                let (label, rest) = self.inline_of(handle);
                self.push(block(
                    "button",
                    serde_json::json!({ "label": label, "href": href }),
                ));
                self.out.extend(rest);
                return;
            }
        }
        if let Some(img) = only_image(handle) {
            self.linked_image(&img, href.as_deref(), "");
            return;
        }
        match href {
            Some(href) => self.wrap(handle, "a", format!("<a href=\"{}\">", esc_attr(&href))),
            None => self.children(handle),
        }
    }

    fn iframe(&mut self, handle: &Handle) {
        match attr(handle, "src").and_then(|s| media_url(&s)) {
            Some(src) => self.push(block(
                "embed",
                serde_json::json!({ "url": src, "title": null }),
            )),
            None => self.warn("iframe without a web address dropped"),
        }
    }

    fn heading(&mut self, handle: &Handle, tag: &str) {
        let level: u64 = tag[1..].parse().unwrap_or(2).clamp(2, 6);
        let (text, rest) = self.inline_of(handle);
        self.flush();
        if has_text(&text) {
            self.out.push(block(
                "heading",
                serde_json::json!({ "text": text, "level": level }),
            ));
        }
        self.out.extend(rest);
    }

    fn list(&mut self, handle: &Handle, ordered: bool) {
        // A list block shows an item's nested list last, and holds nothing
        // outside its items.
        if has_stray_content(handle)
            || ["ul", "ol"]
                .iter()
                .any(|tag| descendants(handle, tag).iter().any(has_stray_content))
            || descendants(handle, "li")
                .iter()
                .any(|li| text_follows_list(li, &mut false))
        {
            self.kept_html(handle, "list");
            return;
        }
        let mut list = block("list", serde_json::json!({ "ordered": ordered }));
        let mut after = Vec::new();
        for child in handle.children.borrow().iter() {
            match tag_of(child).as_deref() {
                Some("li") => {
                    let mut texts = Vec::new();
                    let mut nested = Vec::new();
                    for b in self.sub(child) {
                        match b.kind {
                            BlockKind::Paragraph | BlockKind::Heading => {
                                texts.push(attr_str(&b, "text"));
                            }
                            BlockKind::List => nested.push(b),
                            _ => after.push(b),
                        }
                    }
                    if !texts.is_empty() || !nested.is_empty() {
                        list.children.push(block(
                            "paragraph",
                            serde_json::json!({ "text": texts.join("<br><br>") }),
                        ));
                    }
                    list.children.extend(nested);
                }
                // A list written directly inside a list.
                Some("ul" | "ol") => {
                    let mut flow = Flow::new(false, self.warnings);
                    flow.node(child);
                    list.children.extend(flow.finish());
                }
                _ => {}
            }
        }
        self.flush();
        if !list.children.is_empty() {
            self.out.push(list);
        }
        self.out.extend(after);
    }

    fn quote(&mut self, handle: &Handle) {
        // A quote block holds one run of text, not a quote within it.
        if !descendants(handle, "blockquote").is_empty() {
            self.kept_html(handle, "quote");
            return;
        }
        let mut flow = Flow::new(self.classic, self.warnings);
        let mut citation = String::new();
        for child in handle.children.borrow().iter() {
            if matches!(tag_of(child).as_deref(), Some("cite" | "footer")) {
                citation = flow.inline_of(child).0;
            } else {
                flow.node(child);
            }
        }
        let mut texts = Vec::new();
        let mut rest = Vec::new();
        for b in flow.finish() {
            match b.kind {
                BlockKind::Paragraph | BlockKind::Heading => texts.push(attr_str(&b, "text")),
                _ => rest.push(b),
            }
        }
        self.flush();
        if !texts.is_empty() {
            let mut attrs = serde_json::json!({ "text": texts.join("<br><br>") });
            if !citation.is_empty() {
                attrs["citation"] = citation.into();
            }
            self.out.push(block("quote", attrs));
        }
        self.out.extend(rest);
    }

    /// Keeps an element whose order or nesting no block can say.
    fn kept_html(&mut self, handle: &Handle, what: &str) {
        self.warn(format!("{what} converted to sanitized HTML"));
        self.warn_unshowable_images(handle);
        let html = sanitize_kept(&serialize(handle));
        self.push(block("html", serde_json::json!({ "html": html })));
        self.kept_media(handle);
    }

    /// The sanitizer keeps no players or frames: they follow as blocks.
    fn kept_media(&mut self, handle: &Handle) {
        for frame in descendants(handle, "iframe") {
            self.iframe(&frame);
        }
        // The sanitized HTML already holds a player's fallback content.
        for tag in ["video", "audio"] {
            for media in descendants(handle, tag) {
                self.player(&media, tag);
            }
        }
    }

    fn warn_unshowable_images(&mut self, handle: &Handle) {
        for img in descendants(handle, "img") {
            if attr(&img, "src").and_then(|s| media_url(&s)).is_none() {
                self.warn(NO_IMAGE);
            }
        }
    }

    fn code(&mut self, handle: &Handle) {
        let code = raw_text(handle);
        let code = code.strip_suffix('\n').unwrap_or(&code);
        if !code.trim().is_empty() {
            self.push(block(
                "code",
                serde_json::json!({ "code": code, "language": null }),
            ));
        }
    }

    fn image(&mut self, handle: &Handle) {
        match image_attrs(handle) {
            Some(attrs) => self.push(block("image", attrs)),
            None => self.warn(NO_IMAGE),
        }
    }

    /// An image inside a link. An image block has no link, so a picture
    /// that leads somewhere stays as HTML; a link to the picture's own
    /// file (WordPress's default) adds nothing and is left out.
    fn linked_image(&mut self, img: &Handle, href: Option<&str>, caption: &str) {
        let Some(src) = attr(img, "src").and_then(|s| media_url(&s)) else {
            self.warn(NO_IMAGE);
            return;
        };
        let href = href
            .map(str::trim)
            .filter(|h| !h.is_empty() && !is_script_url(h) && !is_same_picture(h, &src));
        if let Some(href) = href {
            let figcaption = if caption.is_empty() {
                String::new()
            } else {
                format!("<figcaption>{caption}</figcaption>")
            };
            let html = format!(
                "<figure><a href=\"{}\"><img src=\"{}\" alt=\"{}\"></a>{figcaption}</figure>",
                esc_attr(href),
                esc_attr(&src),
                esc_attr(&attr(img, "alt").unwrap_or_default()),
            );
            self.warn("linked image converted to HTML");
            self.push(block("html", serde_json::json!({ "html": html })));
        } else {
            let mut attrs = serde_json::json!({
                "url": src,
                "alt": attr(img, "alt").unwrap_or_default(),
            });
            if !caption.is_empty() {
                attrs["caption"] = caption.into();
            }
            self.push(block("image", attrs));
        }
    }

    fn figure(&mut self, handle: &Handle) {
        let caption = match child_named(handle, "figcaption") {
            Some(c) => self.inline_of(&c).0,
            None => String::new(),
        };
        if has_class(handle, "wp-block-embed") && self.wp_embed(handle, &caption) {
            return;
        }
        // Tables first: the pictures in their cells belong to them. The
        // shortcuts below would leave out anything else the figure says.
        let images = descendants(handle, "img");
        let tables = descendants(handle, "table");
        let alone = !has_other_content(handle);
        if let Some(table) = tables.first() {
            if alone && tables.len() == 1 && descendants(table, "img").len() == images.len() {
                self.table(table, Some(caption));
                return;
            }
        } else if alone && images.len() > 1 {
            self.gallery(handle);
            return;
        } else if let Some(img) = images
            .first()
            // A `<dd>` here is a credit, which only the plain path keeps.
            .filter(|_| alone && descendants(handle, "dd").is_empty())
        {
            let href = descendants(handle, "a")
                .into_iter()
                .find(|a| only_image(a).is_some())
                .and_then(|a| attr(&a, "href"));
            self.linked_image(img, href.as_deref(), &caption);
            return;
        }
        // A player, an embed or plain content, with the caption on it.
        let mut blocks = Vec::new();
        for child in handle.children.borrow().iter() {
            if tag_of(child).as_deref() != Some("figcaption") {
                let mut flow = Flow::new(false, self.warnings);
                flow.node(child);
                blocks.extend(flow.finish());
            }
        }
        self.flush();
        if !caption.is_empty() {
            match blocks.iter_mut().find(|b| {
                matches!(
                    b.kind,
                    BlockKind::Video | BlockKind::Audio | BlockKind::Embed
                )
            }) {
                Some(b) => b.attrs["caption"] = caption.into(),
                None => blocks.push(block("paragraph", serde_json::json!({ "text": caption }))),
            }
        }
        self.out.extend(blocks);
    }

    /// The block editor saves an embed as its address in a wrapper.
    fn wp_embed(&mut self, handle: &Handle, caption: &str) -> bool {
        let url = descendants(handle, "div")
            .iter()
            .find(|d| has_class(d, "wp-block-embed__wrapper"))
            .and_then(|d| media_url(raw_text(d).trim()))
            .filter(|u| !u.contains(char::is_whitespace));
        let Some(url) = url else {
            return false;
        };
        let mut attrs = serde_json::json!({ "url": url, "title": null });
        if !caption.is_empty() {
            attrs["caption"] = caption.into();
        }
        self.push(block("embed", attrs));
        true
    }

    /// Every image under `handle`, in order, as one gallery block.
    fn gallery(&mut self, handle: &Handle) {
        let mut items = Vec::new();
        self.gallery_items(handle, &mut items);
        let caption = match child_named(handle, "figcaption") {
            Some(c) => self.inline_of(&c).0,
            None => String::new(),
        };
        self.flush();
        if items.is_empty() {
            return;
        }
        if items.iter().any(|i| i.attrs.get("caption").is_some()) {
            self.warn("gallery image captions are stored but not shown");
        }
        let mut gallery = block("gallery", serde_json::json!({}));
        gallery.children = items;
        if !caption.is_empty() {
            gallery.attrs["caption"] = caption.clone().into();
        }
        self.out.push(gallery);
        // A gallery shows no caption of its own.
        if !caption.is_empty() {
            self.out
                .push(block("paragraph", serde_json::json!({ "text": caption })));
        }
    }

    fn gallery_items(&mut self, handle: &Handle, items: &mut Vec<Block>) {
        for child in handle.children.borrow().iter() {
            match tag_of(child).as_deref() {
                Some("img") => match image_attrs(child) {
                    Some(attrs) => items.push(block("image", attrs)),
                    None => self.warn(NO_IMAGE),
                },
                Some("figure" | "dl") => {
                    let before = items.len();
                    self.gallery_items(child, items);
                    let caption = child_named(child, "figcaption")
                        .or_else(|| child_named(child, "dd"))
                        .map(|c| self.inline_of(&c).0)
                        .unwrap_or_default();
                    if items.len() == before + 1 && !caption.is_empty() {
                        items[before].attrs["caption"] = caption.into();
                    }
                }
                Some("figcaption" | "dd") => {}
                _ => self.gallery_items(child, items),
            }
        }
    }

    fn buttons(&mut self, handle: &Handle) {
        let (buttons, mut others): (Vec<_>, Vec<_>) = self
            .sub(handle)
            .into_iter()
            .enumerate()
            .partition(|(_, b)| b.kind == BlockKind::Button);
        self.flush();
        // One group where the first button stood; a picture beside a button's
        // words does not break it up.
        let at = buttons.first().map(|(i, _)| *i);
        let after = others.split_off(others.partition_point(|(i, _)| Some(*i) < at));
        self.out.extend(others.into_iter().map(|(_, b)| b));
        if !buttons.is_empty() {
            let mut group = block("buttons", serde_json::json!({}));
            group.children = buttons.into_iter().map(|(_, b)| b).collect();
            self.out.push(group);
        }
        self.out.extend(after.into_iter().map(|(_, b)| b));
    }

    fn player(&mut self, handle: &Handle, tag: &str) {
        let usable = |h: &Handle| attr(h, "src").and_then(|s| media_url(&s));
        let src = usable(handle).or_else(|| descendants(handle, "source").iter().find_map(usable));
        match src {
            Some(src) => self.push(block(tag, serde_json::json!({ "url": src }))),
            None => self.warn(format!("<{tag}> without a web address dropped")),
        }
    }

    /// Keeps the download or transcript links written inside a player.
    fn fallback_links(&mut self, handle: &Handle) {
        for child in handle.children.borrow().iter() {
            let tag = tag_of(child);
            if tag.as_deref() == Some("a") || !descendants(child, "a").is_empty() {
                self.node(child);
            }
        }
        self.flush();
    }

    /// A table block, or sanitized HTML when cells are merged or hold more
    /// than text (the table block cannot say either).
    fn table(&mut self, handle: &Handle, figcaption: Option<String>) {
        let own = match child_named(handle, "caption") {
            Some(c) => self.inline_of(&c).0,
            None => String::new(),
        };
        let caption = [own.as_str(), figcaption.as_deref().unwrap_or_default()]
            .into_iter()
            .filter(|c| !c.is_empty())
            .collect::<Vec<_>>()
            .join("<br>");
        // Rows with whether each is a heading row; footer rows go last.
        let mut rows = Vec::new();
        let mut foot = Vec::new();
        for child in handle.children.borrow().iter() {
            match tag_of(child).as_deref() {
                Some("tr") => rows.push((child.clone(), false)),
                Some(part @ ("thead" | "tbody" | "tfoot")) => {
                    for tr in child.children.borrow().iter() {
                        if tag_of(tr).as_deref() == Some("tr") {
                            if part == "tfoot" {
                                foot.push((tr.clone(), false));
                            } else {
                                rows.push((tr.clone(), part == "thead"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        rows.append(&mut foot);
        let mut header: Option<Vec<String>> = None;
        let mut body = Vec::new();
        for (i, (tr, in_head)) in rows.iter().enumerate() {
            let cells: Vec<Handle> = tr
                .children
                .borrow()
                .iter()
                .filter(|c| matches!(tag_of(c).as_deref(), Some("td" | "th")))
                .cloned()
                .collect();
            let is_header = i == 0
                && (*in_head
                    || (!cells.is_empty()
                        && cells.iter().all(|c| tag_of(c).as_deref() == Some("th"))));
            let mut texts = Vec::new();
            for cell in &cells {
                if is_merged(cell) {
                    self.table_html(handle, figcaption);
                    return;
                }
                let (text, rest) = self.inline_of(cell);
                if !rest.is_empty() {
                    self.table_html(handle, figcaption);
                    return;
                }
                texts.push(text);
            }
            if is_header {
                header = Some(texts);
            } else {
                body.push(texts);
            }
        }
        if header.is_none() && body.is_empty() {
            return;
        }
        let mut attrs = serde_json::json!({ "rows": body });
        if let Some(header) = header {
            attrs["header"] = header.into();
        }
        if !caption.is_empty() {
            attrs["caption"] = caption.into();
        }
        self.push(block("table", attrs));
    }

    fn table_html(&mut self, handle: &Handle, figcaption: Option<String>) {
        self.warn_unshowable_images(handle);
        let mut html = sanitize_kept(&serialize(handle));
        if let Some(caption) = figcaption.filter(|c| !c.is_empty()) {
            html = format!("<figure>{html}<figcaption>{caption}</figcaption></figure>");
        }
        self.warn("table converted to sanitized HTML");
        self.push(block("html", serde_json::json!({ "html": html })));
        self.kept_media(handle);
    }
}

fn tag_of(handle: &Handle) -> Option<String> {
    match &handle.data {
        NodeData::Element { name, .. } => Some(name.local.to_string()),
        _ => None,
    }
}

fn child_named(handle: &Handle, tag: &str) -> Option<Handle> {
    handle
        .children
        .borrow()
        .iter()
        .find(|c| tag_of(c).as_deref() == Some(tag))
        .cloned()
}

fn descendants(handle: &Handle, tag: &str) -> Vec<Handle> {
    let mut out = Vec::new();
    for c in handle.children.borrow().iter() {
        if tag_of(c).as_deref() == Some(tag) {
            out.push(c.clone());
        }
        out.extend(descendants(c, tag));
    }
    out
}

/// The image, when a link holds one image and no words.
fn only_image(handle: &Handle) -> Option<Handle> {
    let images = descendants(handle, "img");
    match images.as_slice() {
        [img] if raw_text(handle).trim().is_empty() => Some(img.clone()),
        _ => None,
    }
}

fn image_attrs(handle: &Handle) -> Option<serde_json::Value> {
    let src = media_url(&attr(handle, "src")?)?;
    Some(serde_json::json!({ "url": src, "alt": attr(handle, "alt").unwrap_or_default() }))
}

fn is_merged(cell: &Handle) -> bool {
    ["colspan", "rowspan"]
        .iter()
        .any(|a| attr(cell, a).is_some_and(|v| v.trim() != "1"))
}

fn has_class(handle: &Handle, class: &str) -> bool {
    attr(handle, "class").is_some_and(|c| c.split_whitespace().any(|c| c == class))
}

fn is_script_url(url: &str) -> bool {
    let scheme: String = url
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .take(11)
        .collect::<String>()
        .to_ascii_lowercase();
    ["javascript:", "vbscript:", "data:"]
        .iter()
        .any(|s| scheme.starts_with(s))
}

const NO_IMAGE: &str = "image dropped: it has no address the site can show";

/// The address of a picture, player or embed, in a form the renderer takes:
/// http(s) or a path from the site root. It refuses anything else, and fails
/// the whole page over it.
fn media_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.starts_with("//") {
        Some(format!("https:{url}"))
    } else {
        ["https://", "http://", "/"]
            .iter()
            .any(|p| url.starts_with(p))
            .then(|| url.to_owned())
    }
}

/// The addresses a button block accepts.
fn is_link_url(url: &str) -> bool {
    ["https://", "http://", "/", "#", "mailto:"]
        .iter()
        .any(|p| url.starts_with(p))
}

/// Whether `href` is an image file of the picture shown from `src`:
/// WordPress shows a resized copy (`name-300x200.jpg`, `name-scaled.jpg`)
/// and links the full file beside it.
fn is_same_picture(href: &str, src: &str) -> bool {
    if let (Some(a), Some(b)) = (host_of(href), host_of(src)) {
        if !a.eq_ignore_ascii_case(b) {
            return false;
        }
    }
    picture_of(href).is_some_and(|p| picture_of(src) == Some(p))
}

/// The host of an absolute address.
fn host_of(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("//"))?;
    rest.split(['/', '?', '#']).next()
}

/// An image address without host, query, extension and size suffix.
fn picture_of(url: &str) -> Option<&str> {
    let url = url.split(['?', '#']).next().unwrap_or(url);
    let path = match url.split_once("//") {
        Some((_, rest)) => &rest[rest.find('/')?..],
        None => url,
    };
    let (stem, ext) = path.rsplit_once('.')?;
    if !["jpg", "jpeg", "png", "gif", "webp", "avif", "svg"]
        .iter()
        .any(|e| ext.eq_ignore_ascii_case(e))
    {
        return None;
    }
    let stem = stem.strip_suffix("-scaled").unwrap_or(stem);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    Some(match stem.rsplit_once('-') {
        Some((name, size))
            if size
                .split_once('x')
                .is_some_and(|(w, h)| digits(w) && digits(h)) =>
        {
            name.strip_suffix("-scaled").unwrap_or(name)
        }
        _ => stem,
    })
}

/// Whether a list has words or media outside its items.
fn has_stray_content(list: &Handle) -> bool {
    list.children.borrow().iter().any(|c| {
        let tag = tag_of(c);
        match tag.as_deref() {
            Some("li" | "ul" | "ol" | "script" | "style") => false,
            Some("img" | "iframe" | "video" | "audio" | "hr") => true,
            _ => {
                !raw_text(c).trim().is_empty()
                    || ["img", "iframe", "video", "audio", "hr"]
                        .iter()
                        .any(|t| !descendants(c, t).is_empty())
            }
        }
    })
}

/// Whether words, a picture or a player follow a list nested in a list item;
/// `seen` says a list has been passed.
fn text_follows_list(handle: &Handle, seen: &mut bool) -> bool {
    handle.children.borrow().iter().any(|c| match &c.data {
        NodeData::Text { contents } => *seen && !contents.borrow().trim().is_empty(),
        _ if matches!(tag_of(c).as_deref(), Some("ul" | "ol")) => {
            *seen = true;
            false
        }
        _ => {
            *seen
                && matches!(
                    tag_of(c).as_deref(),
                    Some("img" | "iframe" | "video" | "audio")
                )
                || text_follows_list(c, seen)
        }
    })
}

/// Whether a figure has words, a player or a frame outside its captions and
/// tables.
fn has_other_content(handle: &Handle) -> bool {
    handle.children.borrow().iter().any(|c| match &c.data {
        NodeData::Text { contents } => !contents.borrow().trim().is_empty(),
        _ => match tag_of(c).as_deref() {
            Some("figcaption" | "dd" | "table" | "script" | "style") => false,
            Some("iframe" | "video" | "audio") => true,
            _ => has_other_content(c),
        },
    })
}

/// Text with every descendant's characters as written; `<br>` is a newline.
fn raw_text(handle: &Handle) -> String {
    let mut out = String::new();
    if let NodeData::Text { contents } = &handle.data {
        out.push_str(&contents.borrow());
    }
    if tag_of(handle).as_deref() == Some("br") {
        out.push('\n');
    }
    for c in handle.children.borrow().iter() {
        out.push_str(&raw_text(c));
    }
    out
}

/// The element and its content as HTML, for the sanitizer.
fn serialize(handle: &Handle) -> String {
    match &handle.data {
        NodeData::Text { contents } => esc(&contents.borrow()),
        NodeData::Element { name, attrs, .. } => {
            let tag = &*name.local;
            let mut out = format!("<{tag}");
            for a in attrs.borrow().iter() {
                let _ = write!(out, " {}=\"{}\"", a.name.local, esc_attr(&a.value));
            }
            out.push('>');
            if matches!(tag, "br" | "img" | "hr" | "input" | "source" | "col") {
                return out;
            }
            for c in handle.children.borrow().iter() {
                out.push_str(&serialize(c));
            }
            let _ = write!(out, "</{tag}>");
            out
        }
        _ => String::new(),
    }
}

fn sanitize_kept(html: &str) -> String {
    use std::collections::{HashMap, HashSet};
    ammonia::Builder::default()
        .tags(HashSet::from([
            "blockquote",
            "cite",
            "pre",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "hr",
            "table",
            "caption",
            "thead",
            "tbody",
            "tfoot",
            "tr",
            "td",
            "th",
            "p",
            "br",
            "ul",
            "ol",
            "li",
            "a",
            "img",
            "b",
            "i",
            "em",
            "strong",
            "code",
            "s",
            "u",
            "sub",
            "sup",
            "del",
            "ins",
            "mark",
        ]))
        .tag_attributes(HashMap::from([
            ("a", HashSet::from(["href", "title"])),
            ("img", HashSet::from(["src", "alt"])),
            ("td", HashSet::from(["colspan", "rowspan"])),
            ("th", HashSet::from(["colspan", "rowspan"])),
        ]))
        .generic_attributes(HashSet::new())
        .attribute_filter(kept_attribute)
        .url_relative(ammonia::UrlRelative::PassThrough)
        .link_rel(None)
        .clean(html)
        .to_string()
}

/// Holds pictures in kept HTML to the addresses an image block takes.
fn kept_attribute<'a>(element: &str, attribute: &str, value: &'a str) -> Option<Cow<'a, str>> {
    if element == "img" && attribute == "src" {
        media_url(value).map(Cow::Owned)
    } else {
        Some(Cow::Borrowed(value))
    }
}

/// Drops the space and line breaks around a paragraph.
fn trim_breaks(mut s: &str) -> &str {
    loop {
        let t = s.trim();
        let t = t.strip_prefix("<br>").unwrap_or(t);
        let t = t.strip_suffix("<br>").unwrap_or(t);
        if t.len() == s.len() {
            return s;
        }
        s = t;
    }
}

/// Whether inline HTML shows anything: a character outside its tags.
fn has_text(html: &str) -> bool {
    let mut in_tag = false;
    html.chars().any(|c| match c {
        '<' => {
            in_tag = true;
            false
        }
        '>' => {
            in_tag = false;
            false
        }
        _ => !in_tag && !c.is_whitespace(),
    })
}

fn attr(handle: &Handle, name: &str) -> Option<String> {
    if let NodeData::Element { attrs, .. } = &handle.data {
        for a in attrs.borrow().iter() {
            if &*a.name.local == name {
                return Some(a.value.to_string());
            }
        }
    }
    None
}

fn attr_str(b: &Block, name: &str) -> String {
    b.attrs
        .get(name)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn block(kind: &str, attrs: serde_json::Value) -> Block {
    let parsed = serde_json::from_value(serde_json::Value::String(kind.to_owned()))
        .unwrap_or(BlockKind::Paragraph);
    Block {
        kind: parsed,
        plugin_kind: None,
        attrs,
        children: Vec::new(),
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn esc_attr(s: &str) -> String {
    esc(s).replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::{convert, NO_IMAGE};
    use serde_json::{json, Value};

    fn blocks(html: &str) -> Value {
        let (doc, _) = convert(html);
        vyasa_core::block::validate(&doc.blocks).expect("valid document");
        serde_json::to_value(&doc.blocks).expect("json")
    }

    fn kinds(html: &str) -> Vec<String> {
        convert(html)
            .0
            .blocks
            .iter()
            .map(|b| b.kind.as_str().to_owned())
            .collect()
    }

    fn text(v: &Value, i: usize) -> &str {
        v[i]["attrs"]["text"].as_str().unwrap_or("")
    }

    #[test]
    fn links_and_bold_outside_a_paragraph_stay_in_one_paragraph() {
        let v = blocks("Read <a href=\"https://example.com/a?b=1&amp;c=2\">the guide</a> and <strong>then</strong> go.");
        assert_eq!(v.as_array().map(Vec::len), Some(1));
        assert_eq!(
            text(&v, 0),
            "Read <a href=\"https://example.com/a?b=1&amp;c=2\">the guide</a> and <strong>then</strong> go."
        );
    }

    #[test]
    fn blank_lines_of_the_classic_editor_start_new_paragraphs() {
        let v = blocks("First line\nsame paragraph.\r\n\r\nSecond <em>one</em>.\n\n\nThird.");
        assert_eq!(v.as_array().map(Vec::len), Some(3));
        assert_eq!(text(&v, 0), "First line<br>same paragraph.");
        assert_eq!(text(&v, 1), "Second <em>one</em>.");
        assert_eq!(text(&v, 2), "Third.");
    }

    #[test]
    fn block_editor_newlines_are_only_whitespace() {
        let v = blocks("<!-- wp:paragraph -->\n<p>a\nb</p>\n<!-- /wp:paragraph -->\n\n<!-- wp:paragraph -->\n<p>c</p>\n<!-- /wp:paragraph -->");
        assert_eq!(v.as_array().map(Vec::len), Some(2));
        assert_eq!(text(&v, 0), "a\nb");
    }

    #[test]
    fn an_image_inside_a_paragraph_is_kept_between_its_text() {
        let html =
            "<p><strong>Before <img src=\"https://e.com/a.jpg\" alt=\"A\"> after</strong></p>";
        let v = blocks(html);
        assert_eq!(kinds(html), ["paragraph", "image", "paragraph"]);
        assert_eq!(text(&v, 0), "<strong>Before </strong>");
        assert_eq!(v[1]["attrs"]["url"], "https://e.com/a.jpg");
        assert_eq!(v[1]["attrs"]["alt"], "A");
        assert_eq!(text(&v, 2), "<strong> after</strong>");
    }

    #[test]
    fn an_image_in_a_caption_shortcode_is_kept() {
        let html = "[caption id=\"x\"]<img src=\"https://e.com/a.jpg\"> A cat[/caption]";
        assert_eq!(kinds(html), ["paragraph", "image", "paragraph"]);
    }

    #[test]
    fn a_gallery_keeps_every_image_in_order() {
        let html = "<figure class=\"wp-block-gallery\">\
            <figure class=\"wp-block-image\"><img src=\"https://e.com/1.jpg\" alt=\"1\"></figure>\
            <figure class=\"wp-block-image\"><img src=\"https://e.com/2.jpg\" alt=\"2\"><figcaption>two</figcaption></figure>\
            <figcaption>All</figcaption></figure>";
        let v = blocks(html);
        assert_eq!(kinds(html), ["gallery", "paragraph"]);
        assert_eq!(v[0]["children"][0]["attrs"]["url"], "https://e.com/1.jpg");
        assert_eq!(v[0]["children"][1]["attrs"]["url"], "https://e.com/2.jpg");
        assert_eq!(v[0]["children"][1]["attrs"]["caption"], "two");
        assert_eq!(v[0]["attrs"]["caption"], "All");
        assert_eq!(text(&v, 1), "All");
    }

    #[test]
    fn a_linked_image_keeps_its_link_unless_it_opens_the_picture() {
        let linked = blocks(
            "<a href=\"https://e.com/page\"><img src=\"https://e.com/a.jpg\" alt=\"A\"></a>",
        );
        assert_eq!(linked[0]["kind"], "html");
        assert_eq!(
            linked[0]["attrs"]["html"],
            "<figure><a href=\"https://e.com/page\"><img src=\"https://e.com/a.jpg\" alt=\"A\"></a></figure>"
        );
        let full = blocks(
            "<a href=\"https://e.com/a.JPG?v=2\"><img src=\"https://e.com/a-300x200.jpg\"></a>",
        );
        assert_eq!(full[0]["kind"], "image");
        let other =
            blocks("<a href=\"https://e.com/other.png\"><img src=\"https://e.com/a.jpg\"></a>");
        assert_eq!(other[0]["kind"], "html");
        let bad = blocks("<a href=\"javascript:x()\"><img src=\"https://e.com/a.jpg\"></a>");
        assert_eq!(bad[0]["kind"], "image");
    }

    #[test]
    fn a_heading_keeps_its_link() {
        let v = blocks("<h2><a href=\"/x\">Title</a></h2><h1>Top</h1>");
        assert_eq!(text(&v, 0), "<a href=\"/x\">Title</a>");
        assert_eq!(v[1]["attrs"]["level"], 2);
    }

    #[test]
    fn buttons_keep_their_address() {
        let html = "<div class=\"wp-block-buttons\">\
            <div class=\"wp-block-button\"><a class=\"wp-block-button__link\" href=\"https://e.com/buy\">Buy</a></div>\
            </div>";
        let v = blocks(html);
        assert_eq!(v[0]["kind"], "buttons");
        assert_eq!(
            v[0]["children"][0]["attrs"],
            json!({"label": "Buy", "href": "https://e.com/buy"})
        );
    }

    #[test]
    fn preformatted_text_keeps_its_lines() {
        let v = blocks("<pre class=\"wp-block-code\"><code>a  b\n  c &lt; d<br>e\n</code></pre>");
        assert_eq!(v[0]["attrs"]["code"], "a  b\n  c < d\ne");
    }

    #[test]
    fn a_plain_table_becomes_a_table_block() {
        let html = "<figure class=\"wp-block-table\"><table><thead><tr><th>Day</th><th>Hours</th></tr></thead>\
            <tbody><tr><td><a href=\"/mon\">Mon</a></td><td>9-5</td></tr></tbody></table>\
            <figcaption>Opening</figcaption></figure>";
        let v = blocks(html);
        assert_eq!(kinds(html), ["table"]);
        assert_eq!(
            v[0]["attrs"],
            json!({"caption": "Opening", "header": ["Day", "Hours"], "rows": [["<a href=\"/mon\">Mon</a>", "9-5"]]})
        );
    }

    #[test]
    fn a_table_with_merged_cells_stays_html_with_its_structure() {
        let v = blocks("<table><caption>C</caption><tr><td colspan=\"2\">A</td></tr><tr><td>b</td><td><a href=\"/c\">c</a></td></tr></table>");
        assert_eq!(v[0]["kind"], "html");
        assert_eq!(
            v[0]["attrs"]["html"],
            "<table><caption>C</caption><tbody><tr><td colspan=\"2\">A</td></tr><tr><td>b</td><td><a href=\"/c\">c</a></td></tr></tbody></table>"
        );
    }

    #[test]
    fn nested_lists_and_quote_paragraphs_do_not_run_together() {
        let v = blocks("<ul>\n<li>A\n<ul><li>Inner</li></ul></li>\n<li>B</li>\n</ul>");
        let items = &v[0]["children"];
        assert_eq!(items[0]["attrs"]["text"], "A");
        assert_eq!(items[1]["kind"], "list");
        assert_eq!(items[1]["children"][0]["attrs"]["text"], "Inner");
        assert_eq!(items[2]["attrs"]["text"], "B");
        let q = blocks("<blockquote><p>First.</p><p>Second.</p><cite>Me</cite></blockquote>");
        assert_eq!(
            q[0]["attrs"],
            json!({"text": "First.<br><br>Second.", "citation": "Me"})
        );
    }

    #[test]
    fn rules_video_and_audio_are_kept() {
        let v = blocks("<hr><video controls><source src=\"https://e.com/v.mp4\"></video><audio src=\"https://e.com/a.mp3\"></audio>");
        assert_eq!(v[0]["kind"], "separator");
        assert_eq!(v[1]["kind"], "video");
        assert_eq!(v[1]["attrs"]["url"], "https://e.com/v.mp4");
        assert_eq!(v[2]["kind"], "audio");
    }

    #[test]
    fn scripts_are_left_out_and_said_so() {
        let (doc, warnings) = convert("<p>ok</p><script>alert(1)</script>");
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(warnings, ["<script> dropped"]);
    }

    #[test]
    fn only_web_addresses_reach_media_and_embed_blocks() {
        let (doc, warnings) = convert(concat!(
            r#"<iframe src="javascript:alert(1)"></iframe>"#,
            r#"<p>x <img src="data:image/png;base64,AAAA"> y</p>"#,
            r#"<video src="clip.mp4"></video>"#,
            r#"<img src="//cdn.example/a.jpg">"#,
        ));
        let out = serde_json::to_string(&doc).unwrap();
        assert!(
            !out.contains("javascript:") && !out.contains("data:"),
            "{out}"
        );
        assert!(!out.contains("clip.mp4"), "{out}");
        assert!(out.contains("https://cdn.example/a.jpg"), "{out}");
        assert_eq!(warnings.len(), 3, "{warnings:?}");
    }

    #[test]
    fn a_table_with_several_pictures_stays_a_table() {
        let (doc, _) = convert(concat!(
            r#"<figure class="wp-block-table"><table><tr>"#,
            r#"<td><img src="https://e/1.jpg"> Red</td><td><img src="https://e/2.jpg"> Blue</td>"#,
            r#"</tr></table><figcaption>Colours</figcaption></figure>"#,
        ));
        let out = serde_json::to_string(&doc).unwrap();
        assert!(out.contains("Red") && out.contains("Blue"), "{out}");
        assert!(out.contains("<table>") && out.contains("Colours"), "{out}");
    }

    #[test]
    fn deep_nesting_keeps_the_text() {
        let html = format!("{}deep words", "<div><span>".repeat(50_000));
        let (doc, warnings) = convert(&html);
        assert!(serde_json::to_string(&doc).unwrap().contains("deep words"));
        assert!(warnings.iter().any(|w| w.contains("nested too deeply")));
    }

    #[test]
    fn a_break_element_and_its_newline_are_one_break() {
        let (doc, _) = convert("Line one<br />\nLine two\n\nNext");
        assert_eq!(doc.blocks.len(), 2);
        assert_eq!(doc.blocks[0].attrs["text"], "Line one<br>Line two");
    }

    #[test]
    fn a_block_editor_embed_becomes_an_embed() {
        let (doc, warnings) = convert(concat!(
            "<!-- wp:embed --><figure class=\"wp-block-embed\">",
            "<div class=\"wp-block-embed__wrapper\">\nhttps://youtube.com/watch?v=x\n</div>",
            "</figure><!-- /wp:embed -->",
        ));
        assert_eq!(doc.blocks[0].kind.as_str(), "embed");
        assert_eq!(doc.blocks[0].attrs["url"], "https://youtube.com/watch?v=x");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn what_the_editor_would_refuse_is_reported() {
        let (_, warnings) = convert("<p>Avoid javascript: URLs</p>");
        assert!(
            warnings.iter().any(|w| w.contains("saved again")),
            "{warnings:?}"
        );
    }

    #[test]
    fn order_and_nesting_no_block_can_say_stay_html() {
        for (html, want) in [
            (
                "<ul><li>A<ul><li>B</li></ul>C</li></ul>",
                "<ul><li>A<ul><li>B</li></ul>C</li></ul>",
            ),
            (
                "<blockquote>A<blockquote>B</blockquote>C</blockquote>",
                "<blockquote>A<blockquote>B</blockquote>C</blockquote>",
            ),
        ] {
            let v = blocks(html);
            assert_eq!(v.as_array().map(Vec::len), Some(1), "{v}");
            assert_eq!(v[0]["attrs"]["html"], want);
        }
    }

    #[test]
    fn a_figure_with_more_than_a_table_or_picture_keeps_all_of_it() {
        for html in [
            "<figure><p>Intro</p><table><tr><td>A</td></tr></table><p>Outro</p></figure>",
            "<figure><table><tr><td>Intro</td></tr></table><table><tr><td>Outro</td></tr></table></figure>",
            "<figure><p>Intro</p><img src=\"https://e.com/a.jpg\"><p>Outro</p></figure>",
            "<figure><table><tr><td>Intro</td></tr></table><iframe src=\"https://e.com/Outro\"></iframe></figure>",
            "<figure><img src=\"https://e.com/Intro.jpg\"><video src=\"https://e.com/Outro.mp4\"></video></figure>",
        ] {
            let out = serde_json::to_string(&blocks(html)).expect("json");
            assert!(out.contains("Intro") && out.contains("Outro"), "{out}");
        }
    }

    #[test]
    fn a_lightbox_button_leaves_a_picture_an_image_block() {
        let html = "<figure><img src=\"https://e.com/a.jpg\"><button><svg></svg></button><figcaption>C</figcaption></figure>";
        assert_eq!(kinds(html), ["image"]);
    }

    #[test]
    fn a_picture_button_beside_a_frame_keeps_its_picture_and_link() {
        let html = "<figure><a class=\"wp-block-button__link\" href=\"/page\"><img src=\"https://e.com/a.jpg\"></a><iframe src=\"https://e.com/x\"></iframe></figure>";
        let v = blocks(html).to_string();
        assert!(v.contains("https://e.com/a.jpg"), "{v}");
        assert!(v.contains("/page"), "{v}");
        assert_eq!(kinds(html), ["html", "embed"]);
    }

    #[test]
    fn a_picture_beside_a_button_label_follows_the_button() {
        let html = "<a class=\"wp-block-button__link\" href=\"/page\">Buy<img src=\"https://e.com/a.jpg\"></a>";
        assert_eq!(kinds(html), ["button", "image"]);
    }

    #[test]
    fn a_picture_in_a_button_does_not_break_up_the_buttons() {
        let html = "<div class=\"wp-block-buttons\"><a class=\"wp-block-button__link\" href=\"/a\">Buy<img src=\"https://e.com/a.jpg\"></a><a class=\"wp-block-button__link\" href=\"/b\">Two</a></div>";
        assert_eq!(kinds(html), ["buttons", "image"]);
        assert_eq!(
            blocks(html)[0]["children"].as_array().map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn a_frame_in_kept_html_becomes_an_embed_after_it() {
        let html =
            "<ul><li>A<ul><li>B</li></ul>C<iframe src=\"https://e.com/x\"></iframe></li></ul>";
        assert_eq!(kinds(html), ["html", "embed"]);
    }

    #[test]
    fn a_player_takes_the_first_source_the_site_can_show() {
        let v =
            blocks("<video><source src=\"a.webm\"><source src=\"https://e.com/v.mp4\"></video>");
        assert_eq!(v[0]["attrs"]["url"], "https://e.com/v.mp4");
    }

    #[test]
    fn a_list_with_content_outside_its_items_stays_as_html() {
        for html in [
            "<ul><li>A</li>C</ul>",
            "<ol><li>A</li><p>C</p></ol>",
            "<ul><li>A</li><img src=\"https://e.com/a.jpg\"></ul>",
        ] {
            assert_eq!(kinds(html), ["html"], "{html}");
        }
        assert_eq!(kinds("<ul>\n <li>A</li>\n <br>\n</ul>"), ["list"]);
    }

    #[test]
    fn a_picture_link_in_any_form_is_kept() {
        for href in ["page.html", "HTTPS://e.com/page", " https://e.com/page "] {
            let html = format!("<a href=\"{href}\"><img src=\"https://e.com/a.jpg\"></a>");
            let v = blocks(&html);
            let kept = v[0]["attrs"]["html"].as_str().unwrap_or_default();
            assert!(
                kept.contains(&format!("href=\"{}\"", href.trim())),
                "{html}: {v:?}"
            );
        }
    }

    #[test]
    fn a_figure_keeps_its_credit_and_kept_html_keeps_preformatted_text() {
        let credit = "<figure><img src=\"https://e.com/a.jpg\"><dl><dd>Credit</dd></dl></figure>";
        assert_eq!(kinds(credit), ["image", "paragraph"]);
        let v = blocks("<blockquote><pre>a  b\nc</pre><blockquote>Q</blockquote></blockquote>");
        let kept = v[0]["attrs"]["html"].as_str().unwrap_or_default();
        assert!(kept.contains("<pre>a  b\nc</pre>"), "{kept}");
    }

    #[test]
    fn kept_html_keeps_headings_rules_and_preformatted_text() {
        let inner = "<h3>T</h3><pre>a  b\nc</pre><hr>";
        for html in [
            format!("<blockquote>{inner}<blockquote>Q</blockquote></blockquote>"),
            format!("<ul><li>{inner}<ul><li>B</li></ul>C</li></ul>"),
        ] {
            let v = blocks(&html);
            let kept = v[0]["attrs"]["html"].as_str().unwrap_or_default();
            for part in ["<h3>T</h3>", "<pre>a  b\nc</pre>", "<hr>"] {
                assert!(kept.contains(part), "{part}: {kept}");
            }
        }
    }

    #[test]
    fn a_picture_after_a_nested_list_keeps_its_place() {
        let v = blocks(r#"<ul><li>A<ul><li>B</li></ul><img src="/a.png"></li></ul>"#);
        let kept = v[0]["attrs"]["html"].as_str().unwrap_or_default();
        let inner = kept.find("<li>B").expect("the inner item is kept");
        let picture = kept.find("/a.png").expect("the picture is kept");
        assert!(inner < picture, "{v:?}");
    }

    #[test]
    fn stray_content_in_an_inner_list_keeps_the_whole_list_as_html() {
        let v = blocks("<ul><li>A<ul><li>B</li>C</ul></li><li>D</li></ul>");
        assert_eq!(v.as_array().map(Vec::len), Some(1), "{v:?}");
        let kept = v[0]["attrs"]["html"].as_str().unwrap_or_default();
        let c = kept.find('C').expect("the stray words are kept");
        assert!(
            c < kept.find("<li>D").expect("the last item is kept"),
            "{v:?}"
        );
        assert_eq!(kinds("<ul><li>A</li><hr><li>B</li></ul>"), ["html"]);
    }

    #[test]
    fn a_picture_link_to_another_host_is_kept() {
        let v = blocks(
            r#"<a href="https://other.example/a.jpg"><img src="https://site.example/a.jpg"></a>"#,
        );
        assert!(v.to_string().contains("other.example"), "{v:?}");
    }

    #[test]
    fn kept_html_takes_only_picture_addresses_the_site_can_show() {
        let (doc, warnings) =
            convert(r#"<ul><li>A</li><img src="clip.png"><img src="//cdn.example/b.png"></ul>"#);
        let v = serde_json::to_value(&doc.blocks).unwrap();
        let kept = v[0]["attrs"]["html"].as_str().unwrap_or_default();
        assert!(!kept.contains("clip.png"), "{kept}");
        assert!(kept.contains("https://cdn.example/b.png"), "{kept}");
        assert!(warnings.iter().any(|w| w == NO_IMAGE), "{warnings:?}");
    }

    #[test]
    fn a_player_keeps_its_fallback_links_once() {
        let v = blocks(
            r#"<video src="/a.mp4"><p><a href="/transcript.txt">Transcript</a></p></video>"#,
        );
        assert_eq!(v.to_string().matches("/transcript.txt").count(), 1, "{v:?}");
        let v = blocks(
            r#"<ul><li>A</li><video src="/a.mp4"><a href="/transcript.txt">T</a></video></ul>"#,
        );
        assert_eq!(v.to_string().matches("/transcript.txt").count(), 1, "{v:?}");
    }
}
