//! What code can find wrong on a site, without a database or a model.
//!
//! [`audit`] takes the pages a signed-out reader can open, the menu, the
//! redirects and the theme's colour pairs, and returns findings. It changes
//! nothing. An address it cannot decide (an archive, a media file, a plugin
//! route) is never reported: a wrong "broken" costs more than a missed one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use vyasa_core::content::types::RESERVED_TYPE_SLUGS;
use vyasa_core::{Block, BlockDocument, BlockKind, PermalinkPattern};
use vyasa_themes::{
    contrast_ratio, media_src_of, ColorSlot, HexColor, TokenSet, CONTRAST_THRESHOLD,
};

use super::links::{pieces, read, visit, Piece, Place, Shape};

/// Words in one run compared between pages.
const RUN: usize = 5;
/// Runs the shorter of two pages needs before they are compared: a sentence
/// shared with a very short page is no copy.
const FEWEST_RUNS: usize = 8;
/// Share of the shorter page's runs, in percent, from which two pages are
/// near copies.
const COPY_PERCENT: usize = 70;
/// Pages that can hold a run before it is boilerplate and is left out of the
/// comparison: without this, a footer on every page compares every page with
/// every other.
const COMMON: usize = 20;
/// Link texts that say nothing about where a link leads.
const VAGUE: [&str; 4] = ["here", "click here", "read more", "this"];

/// A page a signed-out reader can open.
#[derive(Debug, Clone)]
pub struct Page {
    /// The entry's id.
    pub id: i64,
    /// Every address that opens it, the canonical one first.
    pub addresses: Vec<String>,
    /// Its content.
    pub document: BlockDocument,
}

/// Which addresses name an entry, so that one with no page behind it is
/// broken.
#[derive(Debug, Clone)]
pub struct Shapes {
    /// The permalink pattern of posts.
    pub posts: PermalinkPattern,
    /// The first segment of each custom type's addresses.
    pub types: Vec<String>,
}

/// Two theme colours that are read one on the other.
#[derive(Debug, Clone)]
pub struct ColourPair {
    /// Role of the text, for example `text`.
    pub foreground: String,
    /// Role behind it, for example `bg`.
    pub background: String,
    /// Whether these are the dark palette's colours.
    pub dark: bool,
    /// The text colour.
    pub colour: HexColor,
    /// The colour behind it.
    pub behind: HexColor,
}

/// The colour pairs of `tokens` that the audit reads, light and dark. A
/// role without a dark value keeps its light one.
#[must_use]
pub fn theme_pairs(tokens: &TokenSet) -> Vec<ColourPair> {
    let c = &tokens.colors;
    let pairs = [
        ("text", &c.text, "bg", &c.bg),
        ("text", &c.text, "surface", &c.surface),
        ("text_muted", &c.text_muted, "surface", &c.surface),
        ("on_primary", &c.on_primary, "primary", &c.primary),
    ];
    let mut out = Vec::with_capacity(pairs.len() * 2);
    for dark in [false, true] {
        for (foreground, colour, background, behind) in pairs {
            let pick = |slot: &ColorSlot| {
                let dark_value = slot.dark.as_ref().filter(|_| dark);
                dark_value.unwrap_or(&slot.light).clone()
            };
            out.push(ColourPair {
                foreground: foreground.to_owned(),
                background: background.to_owned(),
                dark,
                colour: pick(colour),
                behind: pick(behind),
            });
        }
    }
    out
}

/// Everything one audit reads.
#[derive(Debug, Clone)]
pub struct Site {
    /// The moment of the audit, which decides what timed blocks show.
    pub now: DateTime<Utc>,
    /// The site's own host names, with a port where the address has one.
    pub hosts: Vec<String>,
    /// The pages to audit.
    pub pages: Vec<Page>,
    /// Addresses a reader can open that are not audited, such as those of
    /// entries with a password.
    pub also_open: Vec<String>,
    /// The addresses of the menu items.
    pub menu: Vec<String>,
    /// Redirects, from a path to an address.
    pub redirects: Vec<(String, String)>,
    /// Which addresses are entries.
    pub shapes: Shapes,
    /// The theme's colour pairs.
    pub colours: Vec<ColourPair>,
}

/// What is wrong.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case", deny_unknown_fields)]
pub enum Detail {
    /// Internal addresses that lead to no page a reader can open.
    BrokenLink {
        /// The addresses as written.
        addresses: Vec<String>,
    },
    /// No other page and no menu item leads to the page.
    Orphan {},
    /// A picture with no text alternative.
    MissingAlt {},
    /// A heading more than one level below the one before it.
    SkippedHeading {
        /// The heading's level.
        level: u64,
        /// The level before it; 1 before the first.
        after: u64,
    },
    /// A table with no header row.
    TableWithoutHeader {},
    /// Links whose text does not say where they lead.
    VagueLink {
        /// The addresses as written.
        addresses: Vec<String>,
    },
    /// A colour pair of the theme that is hard to read.
    Contrast {
        /// Role of the text.
        foreground: String,
        /// Role behind it.
        background: String,
        /// Whether the dark palette is meant.
        dark: bool,
        /// The contrast ratio of the two.
        ratio: f64,
    },
    /// Two pages that are near copies.
    Duplicate {
        /// Share of the shorter page's runs of words that both have.
        percent: usize,
    },
}

impl Detail {
    /// Every rule's name.
    pub const KINDS: [&'static str; 8] = [
        "broken_link",
        "orphan",
        "missing_alt",
        "skipped_heading",
        "table_without_header",
        "vague_link",
        "contrast",
        "duplicate",
    ];

    /// The rule's name, as serialized.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::BrokenLink { .. } => "broken_link",
            Self::Orphan {} => "orphan",
            Self::MissingAlt {} => "missing_alt",
            Self::SkippedHeading { .. } => "skipped_heading",
            Self::TableWithoutHeader {} => "table_without_header",
            Self::VagueLink { .. } => "vague_link",
            Self::Contrast { .. } => "contrast",
            Self::Duplicate { .. } => "duplicate",
        }
    }
}

/// One thing wrong at one place.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    /// The page, none for a finding on the theme.
    pub page: Option<i64>,
    /// The other page of a near copy.
    pub other: Option<i64>,
    /// The block, as child indexes from the top of the document; empty when
    /// the finding is about the whole page.
    pub block: Vec<usize>,
    /// What is wrong.
    pub detail: Detail,
}

impl Finding {
    fn at(page: i64, block: &[usize], detail: Detail) -> Self {
        Self {
            page: Some(page),
            other: None,
            block: block.to_vec(),
            detail,
        }
    }
}

/// Finds what code can find on `site`: page findings in page and reading
/// order, then orphans, near copies and contrast.
#[must_use]
pub fn audit(site: &Site) -> Vec<Finding> {
    let addresses = Addresses::new(site);
    let mut out = Vec::new();
    let mut linked: HashSet<i64> = site
        .menu
        .iter()
        .filter_map(|url| addresses.resolve(url).page())
        .collect();
    let mut words = Vec::with_capacity(site.pages.len());
    for page in &site.pages {
        words.push(read_page(site, &addresses, page, &mut linked, &mut out));
    }
    out.extend(
        site.pages
            .iter()
            .filter(|page| !linked.contains(&page.id))
            .map(|page| Finding::at(page.id, &[], Detail::Orphan {})),
    );
    copies(&site.pages, words, &mut out);
    out.extend(site.colours.iter().filter_map(contrast));
    out
}

/// Checks one page's blocks, notes the pages it links to and returns its
/// runs of words.
fn read_page(
    site: &Site,
    addresses: &Addresses<'_>,
    page: &Page,
    linked: &mut HashSet<i64>,
    out: &mut Vec<Finding>,
) -> Vec<u64> {
    let mut heading = 1;
    let mut text = String::new();
    visit(&page.document, site.now, &mut |block, path, place| {
        let mut broken = Vec::new();
        let mut vague = Vec::new();
        let mut shapes = Vec::new();
        for piece in pieces(block, place) {
            let (links, words) = match piece {
                Piece::Html(html) => {
                    let (links, words, found) = read_html(&html);
                    shapes.extend(found);
                    (links, words)
                }
                Piece::Link { href, text } => (vec![(href, text.clone())], text),
            };
            text.push_str(&words);
            text.push(' ');
            for (href, label) in links {
                match addresses.resolve(&href) {
                    Target::Page(id) if id != page.id => {
                        linked.insert(id);
                    }
                    Target::Nothing => broken.push(href.clone()),
                    Target::Page(_) | Target::Unknown => {}
                }
                if is_vague(&label) {
                    vague.push(href);
                }
            }
        }
        if !broken.is_empty() {
            let detail = Detail::BrokenLink { addresses: broken };
            out.push(Finding::at(page.id, path, detail));
        }
        if !vague.is_empty() {
            let detail = Detail::VagueLink { addresses: vague };
            out.push(Finding::at(page.id, path, detail));
        }
        let details = match place {
            // An HTML block writes its own pictures, headings and tables.
            Place::Own if block.kind == BlockKind::Html => html_shapes(&shapes, &mut heading),
            Place::Own => shape_of(block, &mut heading).into_iter().collect(),
            // A gallery leaves out a picture with no source.
            Place::Picture if media_src_of(&block.attrs).is_some() => {
                shape_of(block, &mut heading).into_iter().collect()
            }
            _ => Vec::new(),
        };
        out.extend(
            details
                .into_iter()
                .map(|detail| Finding::at(page.id, path, detail)),
        );
    });
    runs(&text)
}

/// The links, words and shapes of a piece of HTML.
fn read_html(html: &str) -> (Vec<(String, String)>, String, Vec<Shape>) {
    let read = read(html);
    let links = read
        .links
        .iter()
        .map(|(href, start, end)| (href.clone(), read.text[*start..*end].to_owned()))
        .collect();
    (links, read.text, read.shapes)
}

/// What is wrong inside an HTML block, each rule at most once.
fn html_shapes(shapes: &[Shape], heading: &mut u64) -> Vec<Detail> {
    let mut skipped = None;
    for shape in shapes {
        if let Shape::Heading(level) = *shape {
            let after = std::mem::replace(heading, level);
            if level > after + 1 {
                skipped.get_or_insert(Detail::SkippedHeading { level, after });
            }
        }
    }
    let mut out: Vec<Detail> = skipped.into_iter().collect();
    if shapes.contains(&Shape::Picture { named: false }) {
        out.push(Detail::MissingAlt {});
    }
    if shapes.contains(&Shape::Table { named: false }) {
        out.push(Detail::TableWithoutHeader {});
    }
    out
}

/// Whether a gallery shows a listed picture with no words to stand for it.
/// It shows its list only when no child is a picture with a source.
fn unnamed_in_list(gallery: &Block) -> bool {
    let has_child = gallery
        .children
        .iter()
        .any(|child| child.kind == BlockKind::Image && media_src_of(&child.attrs).is_some());
    let items = gallery.attrs.get("items").and_then(Value::as_array);
    !has_child
        && items.into_iter().flatten().any(|item| {
            let url = item.get("url").and_then(Value::as_str);
            let alt = item.get("alt").and_then(Value::as_str);
            url.is_some_and(|url| url.starts_with("https://"))
                && alt.is_none_or(|alt| alt.trim().is_empty())
        })
}

fn is_vague(label: &str) -> bool {
    let label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    VAGUE.iter().any(|vague| label.eq_ignore_ascii_case(vague))
}

/// What is wrong with a block itself; `heading` is the last heading's level.
fn shape_of(block: &Block, heading: &mut u64) -> Option<Detail> {
    let empty = |name: &str| {
        block
            .attrs
            .get(name)
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
    };
    match block.kind {
        BlockKind::Image | BlockKind::MediaText if empty("alt") => Some(Detail::MissingAlt {}),
        BlockKind::Gallery if unnamed_in_list(block) => Some(Detail::MissingAlt {}),
        // A cover's words are a second-level heading.
        BlockKind::Cover if !empty("text") => {
            *heading = 2;
            None
        }
        BlockKind::Heading => {
            // The level the renderer writes.
            let level = block.attrs.get("level").and_then(Value::as_u64);
            let level = level.unwrap_or(2).clamp(2, 6);
            let after = std::mem::replace(heading, level);
            (level > after + 1).then_some(Detail::SkippedHeading { level, after })
        }
        BlockKind::Table => {
            let header = block.attrs.get("header").and_then(Value::as_array);
            let named = header.is_some_and(|cells| {
                cells
                    .iter()
                    .any(|cell| cell.as_str().is_some_and(|c| !c.trim().is_empty()))
            });
            (!named).then_some(Detail::TableWithoutHeader {})
        }
        _ => None,
    }
}

/// Hashes of the text's runs of [`RUN`] words, each once.
fn runs(text: &str) -> Vec<u64> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut runs: Vec<u64> = words
        .windows(RUN)
        .map(|run| {
            let mut hasher = DefaultHasher::new();
            run.hash(&mut hasher);
            hasher.finish()
        })
        .collect();
    runs.sort_unstable();
    runs.dedup();
    runs
}

/// Compares only pages that share a run, found through an index of runs.
/// Runs held by more than [`COMMON`] pages count for neither side.
fn copies(pages: &[Page], mut words: Vec<Vec<u64>>, out: &mut Vec<Finding>) {
    let mut held: HashMap<u64, usize> = HashMap::new();
    for run in words.iter().flatten() {
        *held.entry(*run).or_default() += 1;
    }
    for runs in &mut words {
        runs.retain(|run| held[run] <= COMMON);
    }
    drop(held);
    let mut holders: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut shared = vec![0_usize; pages.len()];
    for (index, runs) in words.iter().enumerate() {
        let mut seen = Vec::new();
        for run in runs {
            let holders = holders.entry(*run).or_default();
            for &earlier in holders.iter() {
                if shared[earlier] == 0 {
                    seen.push(earlier);
                }
                shared[earlier] += 1;
            }
            holders.push(index);
        }
        seen.sort_unstable();
        for earlier in seen {
            let shorter = runs.len().min(words[earlier].len());
            let percent = std::mem::take(&mut shared[earlier]) * 100 / shorter;
            if shorter >= FEWEST_RUNS && percent >= COPY_PERCENT {
                out.push(Finding {
                    page: Some(pages[earlier].id),
                    other: Some(pages[index].id),
                    block: Vec::new(),
                    detail: Detail::Duplicate { percent },
                });
            }
        }
    }
}

fn contrast(pair: &ColourPair) -> Option<Finding> {
    let ratio = contrast_ratio(&pair.colour, &pair.behind);
    (ratio < CONTRAST_THRESHOLD).then(|| Finding {
        page: None,
        other: None,
        block: Vec::new(),
        detail: Detail::Contrast {
            foreground: pair.foreground.clone(),
            background: pair.background.clone(),
            dark: pair.dark,
            ratio,
        },
    })
}

/// Where an address leads.
#[derive(Clone, Copy)]
enum Target {
    /// An audited page.
    Page(i64),
    /// No page a reader can open, though it names one.
    Nothing,
    /// Elsewhere, or somewhere the audit cannot decide.
    Unknown,
}

impl Target {
    const fn page(self) -> Option<i64> {
        match self {
            Self::Page(id) => Some(id),
            Self::Nothing | Self::Unknown => None,
        }
    }
}

struct Addresses<'a> {
    hosts: &'a [String],
    shapes: &'a Shapes,
    /// Path to the audited page it opens, or `None` for another open one.
    open: HashMap<String, Option<i64>>,
    redirects: BTreeMap<String, &'a str>,
}

impl<'a> Addresses<'a> {
    fn new(site: &'a Site) -> Self {
        let mut open: HashMap<String, Option<i64>> = site
            .also_open
            .iter()
            .map(|address| (key(address), None))
            .collect();
        for page in &site.pages {
            for address in &page.addresses {
                open.insert(key(address), Some(page.id));
            }
        }
        let redirects = site
            .redirects
            .iter()
            .map(|(from, to)| (key(from), to.as_str()))
            .collect();
        Self {
            hosts: &site.hosts,
            shapes: &site.shapes,
            open,
            redirects,
        }
    }

    /// The entry first, then the redirect, as the site decides.
    fn resolve(&self, address: &str) -> Target {
        let Some(path) = self.path(address) else {
            return Target::Unknown;
        };
        if let Some(page) = self.open.get(&path) {
            return page.map_or(Target::Unknown, Target::Page);
        }
        if let Some(to) = self.redirects.get(&path) {
            // Chains are collapsed when a redirect is added.
            return match self.path(to) {
                Some(to) => match self.open.get(&to) {
                    Some(page) => page.map_or(Target::Unknown, Target::Page),
                    None => self.missing(&to),
                },
                None => Target::Unknown,
            };
        }
        self.missing(&path)
    }

    /// What a path with no open page behind it is.
    fn missing(&self, path: &str) -> Target {
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        let file = segments.last().is_some_and(|last| last.contains('.'));
        let entry = match segments.as_slice() {
            _ if file => false,
            ["post", _] => true,
            // A page's address is one segment that no route has taken. A
            // custom type's base is its archive.
            [slug] => {
                !slug.is_empty()
                    && !RESERVED_TYPE_SLUGS.contains(slug)
                    && *slug != "docs"
                    && !self.shapes.types.iter().any(|base| base == slug)
            }
            [first, ..] => {
                self.shapes.types.iter().any(|base| base == first)
                    || (!RESERVED_TYPE_SLUGS.contains(first)
                        && self.shapes.posts.slug_from(path).is_some())
            }
            [] => false,
        };
        if entry {
            Target::Nothing
        } else {
            Target::Unknown
        }
    }

    fn path(&self, address: &str) -> Option<String> {
        own_path(self.hosts, address)
    }
}

/// The path an internal address asks for, as it is compared; `None` for an
/// address that leaves the site, stays on the page or depends on where it is
/// read.
pub(crate) fn own_path(hosts: &[String], address: &str) -> Option<String> {
    let address = address.trim();
    let absolute = ["https://", "http://"].iter().find_map(|scheme| {
        let head = address.get(..scheme.len())?;
        head.eq_ignore_ascii_case(scheme)
            .then(|| &address[scheme.len()..])
    });
    let rest = absolute.or_else(|| address.strip_prefix("//"));
    match rest {
        Some(rest) => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let (host, path) = rest.split_at(end);
            hosts
                .iter()
                .any(|own| own.eq_ignore_ascii_case(host))
                .then(|| key(path))
        }
        None => address.starts_with('/').then(|| key(address)),
    }
}

/// An address as it is compared: no query, fragment or slash at the end, and
/// percent escapes decoded.
pub(crate) fn key(address: &str) -> String {
    let path = address.split(['?', '#']).next().unwrap_or("");
    let path = decoded(path.trim_end_matches('/'));
    if path.is_empty() {
        "/".to_owned()
    } else {
        path
    }
}

pub(crate) fn decoded(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| path.get(at + 1..at + 3))
            .flatten()
            .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(byte) = escaped {
            out.push(byte);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests;
