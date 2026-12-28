//! Links into a docs version that a change has broken. No model is used.
//!
//! Only a link that opened before the change and does not open after it is
//! reported. A link that was already broken is the site audit's finding.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use vyasa_core::docs_bundles::chrome::encoded_path;
use vyasa_core::BlockDocument;

use crate::audit::links::{links, pieces, read, visit, Piece};
use crate::audit::rules::{key, own_path};

/// One page of a docs version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocPage {
    /// Path under the version's address; empty for its front page.
    pub path: String,
    /// The page's title.
    pub title: String,
    /// The page's words, or a fingerprint of them: only compared for equality.
    pub text: String,
}

/// One version of a documentation set, as a site serves it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Version {
    /// Address of the version, for example `/docs/engine/1.2`.
    pub base: String,
    /// Its pages.
    pub pages: Vec<DocPage>,
    /// Old paths, each with the path it leads to. A target outside the
    /// version is a whole address: it starts with `/` or has a scheme.
    pub redirects: Vec<(String, String)>,
}

/// The words of `document`, one space between them.
#[must_use]
pub fn words(document: &BlockDocument, now: DateTime<Utc>) -> String {
    let mut text = String::new();
    visit(document, now, &mut |block, _, place| {
        for piece in pieces(block, place) {
            let found = match piece {
                Piece::Html(html) => read(&html).text,
                Piece::Link { text, .. } => text,
            };
            for word in found.split_whitespace() {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(word);
            }
        }
    });
    text
}

/// A version that stopped being served as it was. A version added beside an
/// older one that stays is not a change: no link stops working.
#[derive(Debug, Clone)]
pub struct Change {
    /// The version as it was.
    pub before: Version,
    /// What took its place: new content at the same address, another
    /// address, or nothing.
    pub after: Option<Version>,
}

/// What became of the address a link asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Broken {
    /// One page is clearly the old one, at this address.
    Moved {
        /// The new address.
        to: String,
    },
    /// No page takes its place.
    Gone,
}

/// Where a link stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holder {
    /// In an entry.
    Entry {
        /// The entry's id.
        id: i64,
        /// The block that holds it, as child indexes from the top.
        block: Vec<usize>,
    },
    /// In a menu item.
    Menu {
        /// The item's id.
        item: i64,
    },
}

/// One link the change broke.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Where the link stands.
    pub holder: Holder,
    /// The address as written.
    pub href: String,
    /// The link's text; empty for a menu item.
    pub text: String,
    /// What became of the address.
    pub broken: Broken,
    /// A person has to see to it: a button whose page is gone.
    pub flag: bool,
}

/// The links `changes` broke, in `entries` (by id and content) and in
/// `menu` (by item id and address). `hosts` are the site's own.
#[must_use]
pub fn findings<'a>(
    changes: &[Change],
    hosts: &[String],
    entries: impl IntoIterator<Item = (i64, &'a BlockDocument)>,
    menu: impl IntoIterator<Item = (i64, &'a str)>,
    now: DateTime<Utc>,
) -> Vec<Finding> {
    let mut out = Vec::new();
    for (id, document) in entries {
        for link in links(document, now) {
            if let Some(broken) = judge(changes, hosts, &link.href) {
                out.push(Finding {
                    flag: link.button && broken == Broken::Gone,
                    holder: Holder::Entry {
                        id,
                        block: link.block,
                    },
                    href: link.href,
                    text: link.text,
                    broken,
                });
            }
        }
    }
    for (item, url) in menu {
        if let Some(broken) = judge(changes, hosts, url) {
            out.push(Finding {
                holder: Holder::Menu { item },
                flag: false,
                href: url.to_owned(),
                text: String::new(),
                broken,
            });
        }
    }
    out
}

/// What `changes` did to `href`, or `None` when it still opens, never did or
/// is no address of a changed version.
#[must_use]
pub fn judge(changes: &[Change], hosts: &[String], href: &str) -> Option<Broken> {
    let asked = own_path(hosts, href)?;
    // The longest address wins: one version's may hold another's.
    let (change, path) = changes
        .iter()
        .filter_map(|change| Some((change, under(&asked, &key(&change.before.base))?)))
        .max_by_key(|(change, _)| change.before.base.len())?;
    let before = &change.before;
    if !opens(before, path) {
        return None;
    }
    let Some(after) = &change.after else {
        return Some(Broken::Gone);
    };
    if key(&after.base) == key(&before.base) && opens(after, path) {
        return None;
    }
    Some(
        successor(before, after, path).map_or(Broken::Gone, |found| Broken::Moved {
            to: address(&after.base, &found),
        }),
    )
}

/// Whether `href` must not be reported: one of the `served` versions still
/// opens it, or it lies below an `unknown` address, one that could not be
/// read. An address of one version may also be served by another: a bundle's
/// page by a redirect of the entries' docs, and the other way round. Below a
/// bundle's address the site shows no entry, so there the entries' docs count
/// only through a redirect.
#[must_use]
pub fn still_opens<'a>(
    served: impl IntoIterator<Item = &'a Version>,
    unknown: impl IntoIterator<Item = &'a str>,
    hosts: &[String],
    href: &str,
) -> bool {
    let Some(asked) = own_path(hosts, href) else {
        return false;
    };
    let found: Vec<(&Version, &str)> = served
        .into_iter()
        .filter_map(|version| Some((version, under(&asked, &key(&version.base))?)))
        .collect();
    let bundle = found
        .iter()
        .any(|(version, _)| version.base != ENTRIES_BASE);
    found.iter().any(|&(version, path)| {
        let hidden = bundle
            && version.base == ENTRIES_BASE
            && !version.redirects.iter().any(|(from, _)| from == path);
        !hidden && opens(version, path)
    }) || unknown
        .into_iter()
        .any(|base| under(&asked, &key(base)).is_some())
}

/// The rest of `path` under `base`, empty for `base` itself.
fn under<'a>(path: &'a str, base: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(base.trim_end_matches('/'))?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

/// Whether a redirect's target lies outside its version.
fn outside(target: &str) -> bool {
    target.starts_with('/') || target.contains("://")
}

fn address(base: &str, path: &str) -> String {
    if outside(path) {
        return path.to_owned();
    }
    let base = base.trim_end_matches('/');
    if path.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{path}")
    }
}

/// Redirects followed before an address counts as not opening.
const HOPS: usize = 5;

/// The address of the entries' own docs; a bundle's is below it.
const ENTRIES_BASE: &str = "/docs";

/// Where an address of a version ends up.
enum End<'a> {
    /// A page of the version.
    Page(&'a str),
    /// An address outside it.
    Outside,
}

/// Whether `path` is a page. A bundle's front page is one only when the bundle
/// has it; the entries' front page is the site's, and stands while any entry
/// does.
fn is_page(version: &Version, path: &str) -> bool {
    (path.is_empty() && version.base == ENTRIES_BASE && !version.pages.is_empty())
        || version.pages.iter().any(|page| page.path == path)
}

/// Follows the redirects from `path`; `None` when it leads nowhere.
fn follow<'a>(version: &'a Version, mut path: &'a str) -> Option<End<'a>> {
    for hop in 0..=HOPS {
        if is_page(version, path) {
            return Some(End::Page(path));
        }
        if hop == HOPS {
            break;
        }
        // A redirect is only as good as where it leads.
        let (_, to) = version.redirects.iter().find(|(from, _)| from == path)?;
        if outside(to) {
            return Some(End::Outside);
        }
        // The entries' targets are addresses; a bundle's are page paths, in
        // which `#` and `?` are part of the name.
        path = if version.base == ENTRIES_BASE {
            to.split(['#', '?']).next().unwrap_or_default()
        } else {
            to
        }
        .trim_matches('/');
    }
    None
}

fn opens(version: &Version, path: &str) -> bool {
    follow(version, path).is_some()
}

/// What in `after` is clearly the old `path` of `before`, as it is written
/// after the version's address: a page's path or a bundle's redirect target
/// percent-encoded, another redirect target as `after` has it.
fn successor(before: &Version, after: &Version, path: &str) -> Option<String> {
    // Reached only when the address stopped opening, so the same path or a
    // redirect in `after` means the version has another address now.
    if is_page(after, path) {
        return Some(encoded_path(path));
    }
    let kept = after.redirects.iter().find(|(from, _)| from == path);
    if let Some((_, to)) = kept.filter(|_| opens(after, path)) {
        // A bundle's page path is encoded as the public route encodes it.
        return Some(if after.base == ENTRIES_BASE || outside(to) {
            to.clone()
        } else {
            encoded_path(to)
        });
    }
    // An old address of the old version stands for the page it led to.
    let Some(End::Page(path)) = follow(before, path) else {
        return None;
    };
    if is_page(after, path) {
        return Some(encoded_path(path));
    }
    let old = before.pages.iter().find(|page| page.path == path)?;
    let was: BTreeSet<&str> = before.pages.iter().map(|page| page.path.as_str()).collect();
    let is: BTreeSet<&str> = after.pages.iter().map(|page| page.path.as_str()).collect();
    let only = |same: &dyn Fn(&DocPage) -> bool| {
        let mut new = after
            .pages
            .iter()
            .filter(|page| !was.contains(page.path.as_str()) && same(page));
        let found = new.next()?;
        let alone = new.next().is_none()
            && before
                .pages
                .iter()
                .filter(|page| !is.contains(page.path.as_str()) && same(page))
                .count()
                == 1;
        alone.then(|| encoded_path(&found.path))
    };
    only(&|page| !old.text.trim().is_empty() && page.text == old.text)
        .or_else(|| only(&|page| !old.title.trim().is_empty() && page.title == old.title))
}

#[cfg(test)]
mod tests;
