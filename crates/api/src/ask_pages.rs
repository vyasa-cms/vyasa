//! The site's public pages, as "Ask this site" searches and reads them:
//! [`vyasa_ai::ask::Pages`] over [`crate::public_search`], which decides on
//! every call what anyone can open.
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the public route that answers questions is its first caller"
    )
)]

use vyasa_ai::ask::{Hits, Pages, Source};
use vyasa_common::AppError;
use vyasa_search::docs::MAX_QUERY_BYTES;

use crate::public_search::{read, search, DocsVersions, Found, Missing, PageRef, MAX_PAGES};
use crate::state::AppState;

/// The pages of one site.
pub struct SitePages<'a>(pub &'a AppState);

impl Pages for SitePages<'_> {
    type Id = PageRef;

    /// Docs come from the default version of each product. Another version is
    /// searched too when `words` name it.
    async fn search(&self, words: &str, limit: usize) -> Result<Hits<PageRef>, AppError> {
        let query = plain_words(words);
        let others = named_versions(self.0, words).await;
        if others.is_empty() {
            let found = search(self.0, &query, DocsVersions::Default, limit).await?;
            return Ok(hits(found.pages, found.missing.is_empty(), limit));
        }
        // All versions at once, so ask for more pages than are kept.
        let mut found = search(self.0, &query, DocsVersions::All, MAX_PAGES).await?;
        found.pages.retain(|f| match &f.page {
            PageRef::Entry(_) => true,
            PageRef::Docs {
                product, version, ..
            } => others.wants(product, version),
        });
        let complete = !found.missing.iter().any(|m| match m {
            Missing::Entries | Missing::AllDocs => true,
            Missing::Docs {
                product, version, ..
            } => others.wants(product, version),
        });
        Ok(hits(found.pages, complete, limit))
    }

    async fn read(&self, page: &PageRef) -> Result<Option<String>, AppError> {
        Ok(read(self.0, page).await?.map(|p| p.text))
    }
}

fn hits(pages: Vec<Found>, complete: bool, limit: usize) -> Hits<PageRef> {
    let pages = pages.into_iter().take(limit).map(|f| Source {
        version: match &f.page {
            PageRef::Entry(_) => None,
            PageRef::Docs { version, .. } => Some(version.clone()),
        },
        page: f.page,
        title: f.title,
        url: f.url,
    });
    Hits {
        pages: pages.collect(),
        complete,
    }
}

/// The docs versions, as product and slug, that are not the default of their
/// product.
#[derive(Default)]
struct Named {
    /// Those the words name.
    named: Vec<(String, String)>,
    /// Those they do not. A product without a default version has none here:
    /// nothing says which of its versions to leave out.
    unnamed: Vec<(String, String)>,
}

impl Named {
    fn is_empty(&self) -> bool {
        self.named.is_empty()
    }

    /// Whether a page of this version is kept: any version except one that is
    /// neither its product's default nor named.
    fn wants(&self, product: &str, version: &str) -> bool {
        !self
            .unnamed
            .iter()
            .any(|(p, v)| p == product && v == version)
    }
}

async fn named_versions(state: &AppState, words: &str) -> Named {
    let mut out = Named::default();
    let Some(docs) = state.docs_bundles.as_ref() else {
        return out;
    };
    // Not loaded: the search itself reports it.
    let Some(request) = docs.map_for_request().await else {
        return out;
    };
    let map = &request.map;
    for product in map.products() {
        let default = map.latest_active(product).map(|c| c.slug.as_str());
        for channel in map.channels(product) {
            if channel.active_bundle.is_none() || Some(channel.slug.as_str()) == default {
                continue;
            }
            let this = (product.to_owned(), channel.slug.clone());
            if names_version(words, &channel.slug) {
                out.named.push(this);
            } else if default.is_some() {
                out.unnamed.push(this);
            }
        }
    }
    out
}

/// Whether a word of `text` is the version `slug`, with or without a leading
/// `v`, or a patch release of it (`0.3.1` for `0-3`). A slug has dashes where
/// people write dots.
fn names_version(text: &str, slug: &str) -> bool {
    fn bare(word: &str) -> String {
        let word = word.to_lowercase().replace('-', ".");
        match word.strip_prefix('v') {
            Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => rest.to_owned(),
            _ => word,
        }
    }
    let slug = bare(slug);
    text.split_whitespace().any(|word| {
        let word = bare(word.trim_matches(|c: char| !c.is_alphanumeric()));
        word.strip_prefix(slug.as_str())
            .is_some_and(|rest| rest.is_empty() || (slug.contains('.') && rest.starts_with('.')))
    })
}

/// The different words of `text` in lower case, as the index splits them, up
/// to the length a search takes. Nothing in the result is query syntax: a
/// question with a dash, a quote or a capital `NOT` is still only words.
fn plain_words(text: &str) -> String {
    let mut out = String::new();
    let mut seen = std::collections::HashSet::new();
    for word in text.split(|c: char| !c.is_alphanumeric()) {
        let word = word.to_lowercase();
        if word.is_empty() || !seen.insert(word.clone()) {
            continue;
        }
        if out.is_empty() {
            // A language written without spaces can be one long word.
            let end = word.floor_char_boundary(MAX_QUERY_BYTES);
            out.push_str(&word[..end]);
        } else if out.len() + 1 + word.len() <= MAX_QUERY_BYTES {
            out.push(' ');
            out.push_str(&word);
        } else {
            break;
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::public_search::tests::{docs_page, entry, site, Site};

    async fn found(site: &Site, words: &str) -> Hits<PageRef> {
        SitePages(&site.state)
            .search(words, 10)
            .await
            .expect("search")
    }

    fn versions(hits: &Hits<PageRef>) -> Vec<&str> {
        hits.pages
            .iter()
            .filter_map(|p| p.version.as_deref())
            .collect()
    }

    #[test]
    fn a_question_becomes_plain_words() {
        assert_eq!(
            plain_words("What's NOT in v0.4 -- \"beta\" -or* what?"),
            "what s not in v0 4 beta or"
        );
        assert_eq!(plain_words("?!"), "");
        let long = (0..100).map(|n| format!("word{n}")).collect::<Vec<_>>();
        let long = long.join(" ");
        let cut = plain_words(&long);
        assert!(cut.len() <= 256 && cut.len() > 245, "{}", cut.len());
        assert!(
            long.contains(&format!("{cut} ")),
            "cut between words: {cut}"
        );
        // Three bytes a letter, and 256 is not a multiple of three.
        assert_eq!(plain_words(&"漢".repeat(200)).len(), 255);
    }

    #[test]
    fn a_version_is_named_by_a_whole_word() {
        for (text, slug, named) in [
            ("How do I install 0.3?", "0-3", true),
            ("Is it in v0.3.", "0-3", true),
            ("Is it in V0.3", "v0-3", true),
            ("in the 0-3 docs", "0-3", true),
            ("new in 0.3.1", "0-3", true),
            ("new in 0.31", "0-3", false),
            ("new in 10.3", "0-3", false),
            ("version 2.5", "2", false),
            ("the next release", "next", true),
            ("nextest", "next", false),
        ] {
            assert_eq!(names_version(text, slug), named, "{text} / {slug}");
        }
    }

    #[tokio::test]
    async fn an_open_page_is_found_by_a_question_and_read() {
        let site = site().await;
        site.add(entry(100, "openword"), "openword").await;
        let mut draft = entry(101, "openword");
        draft.status = vyasa_db::content_models::PostStatus::Draft;
        site.add(draft, "openword").await;

        for question in ["Is openword - NOT \"it\" -- here?", "-openword"] {
            let hits = found(&site, question).await;
            assert!(hits.complete);
            assert_eq!(hits.pages.len(), 1, "{question}");
            assert_eq!(hits.pages[0].page, PageRef::Entry(100));
            assert_eq!(hits.pages[0].title, "Entry 100");
            assert!(hits.pages[0].url.ends_with("entry-100"));
            assert_eq!(hits.pages[0].version, None);
        }
        let pages = SitePages(&site.state);
        let text = pages.read(&PageRef::Entry(100)).await.unwrap().unwrap();
        assert!(
            text.contains("openword.\n\nThe second paragraph."),
            "{text}"
        );
        assert_eq!(pages.read(&PageRef::Entry(101)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_question_longer_than_a_search_is_searched() {
        let site = site().await;
        site.add(entry(100, "openword"), "openword").await;
        let filler = (0..40).map(|n| format!("filler{n}")).collect::<Vec<_>>();
        let question = format!("openword {}", filler.join(" "));
        assert!(question.len() > MAX_QUERY_BYTES);
        assert_eq!(found(&site, &question).await.pages.len(), 1);
    }

    #[tokio::test]
    async fn another_docs_version_is_searched_only_when_it_is_named() {
        let site = site().await;
        for (slug, latest) in [("0-1", false), ("0-2", false), ("0-3", true)] {
            let id = site.docs_version(slug, "commonword", Some(latest)).await;
            // 0-1 has no index: that matters only to a question about it.
            if slug != "0-1" {
                site.build(&id);
            }
        }
        let hits = found(&site, "commonword").await;
        assert_eq!(versions(&hits), ["0-3"]);
        assert_eq!(hits.pages[0].page, docs_page("0-3"));
        assert!(hits.complete);

        let hits = found(&site, "commonword in v0.2?").await;
        assert_eq!(versions(&hits), ["0-3", "0-2"]);
        assert!(hits.complete);
        let one = SitePages(&site.state)
            .search("commonword in v0.2?", 1)
            .await
            .unwrap();
        assert_eq!(versions(&one), ["0-3"], "the limit holds");
    }

    #[tokio::test]
    async fn a_version_with_an_index_that_is_not_named_is_left_out() {
        let site = site().await;
        for (slug, latest) in [("0-1", false), ("0-2", false), ("0-3", true)] {
            let id = site.docs_version(slug, "commonword", Some(latest)).await;
            site.build(&id);
        }
        let hits = found(&site, "commonword in 0.2").await;
        assert_eq!(versions(&hits), ["0-3", "0-2"]);
    }

    #[tokio::test]
    async fn an_entry_is_found_by_a_question_that_names_a_version() {
        let site = site().await;
        site.add(entry(100, "commonword"), "commonword").await;
        for (slug, latest) in [("0-2", false), ("0-3", true)] {
            let id = site.docs_version(slug, "commonword", Some(latest)).await;
            site.build(&id);
        }
        let hits = found(&site, "commonword in 0.2").await;
        assert!(hits.pages.iter().any(|p| p.page == PageRef::Entry(100)));
        assert_eq!(versions(&hits), ["0-3", "0-2"]);
    }

    #[tokio::test]
    async fn no_version_is_left_out_of_a_product_without_a_default() {
        let site = site().await;
        for slug in ["0-1", "0-2"] {
            let id = site.docs_version(slug, "commonword", Some(false)).await;
            site.build(&id);
        }
        let hits = found(&site, "commonword in 0.2").await;
        let mut found = versions(&hits);
        found.sort_unstable();
        assert_eq!(found, ["0-1", "0-2"]);
        assert!(hits.complete);
    }

    #[tokio::test]
    async fn a_part_that_was_not_searched_is_not_called_complete() {
        let mut site = site().await;
        site.docs_version("0-2", "commonword", Some(false)).await;
        let id = site.docs_version("0-3", "commonword", Some(true)).await;
        site.build(&id);
        assert!(found(&site, "commonword").await.complete);
        assert!(!found(&site, "commonword in 0.2").await.complete);
        site.state.search_index = None;
        assert!(!found(&site, "commonword").await.complete);
    }
}
