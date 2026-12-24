//! The verify job of an imported docs bundle (docs bundles stage 2b, step 2; design section 5, step 2).
//!
//! Runs off the request, after an import records a bundle as `uploaded`: fetches the stored archive, unpacks and checks
//! it ([`vyasa_core::docs_bundles::verify::check_archive`]: hashes, schema, paths, size bound, and every `pages`/`nav`
//! HTML file a fixed point of [`vyasa_themes::sanitize_docs_html`]), builds its search index and asks it one probe
//! query. All of it passing moves the bundle `uploaded` -> `verified`; a refusal moves it to `refused` and logs the
//! reason (the table has no reason column). Both moves are compare-and-set, so two jobs on one bundle never both
//! decide. A job claims its bundle and one of the node's unpack slots ([`vyasa_core::docs_bundles::warm::Claim`])
//! before it reads the archive, so jobs on one bundle never run together and all of them share the warm-up's bound.
//! An internal error (storage, disk, another job on the bundle) leaves the bundle `uploaded` for a later run.

use std::sync::Arc;

use vyasa_common::AppError;
use vyasa_core::docs_bundles::verify::check_archive;
use vyasa_core::docs_bundles::warm::storage_path;
use vyasa_core::media::storage::StorageBackend;

use crate::public::docs_bundles::DocsBundles;
use crate::public::docs_search::IndexState;

/// What a run of the job did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The bundle passed and is now `verified`.
    Verified,
    /// The bundle was refused for this reason and is now `refused`.
    Refused(String),
    /// The bundle was not `uploaded` (already decided, or moved by another job); it is in this state.
    Skipped(String),
}

fn internal(message: impl std::fmt::Display) -> AppError {
    AppError::internal_msg(format!("docs bundle verify: {message}"))
}

/// Verifies `bundle_id`, which `storage` holds and `docs.repo` records.
///
/// # Errors
/// Not found for a bundle that is not recorded; the storage, disk or database error otherwise (the bundle stays
/// `uploaded`).
pub async fn verify(
    docs: &Arc<DocsBundles>,
    storage: &dyn StorageBackend,
    bundle_id: &str,
) -> Result<Outcome, AppError> {
    let row = docs
        .repo
        .bundle(bundle_id)
        .await?
        .ok_or_else(|| AppError::not_found("docs bundle", bundle_id))?;
    if row.state != "uploaded" {
        return Ok(Outcome::Skipped(row.state));
    }
    // One job per bundle, and every job holds one of the node's unpack slots from before the archive is read until
    // its check ends: imports arriving together queue here instead of each holding an archive in memory.
    let Some(claim) = docs.unpacking.claim(bundle_id).await? else {
        return Err(internal(format!(
            "{bundle_id} is being verified or unpacked by another job"
        )));
    };
    let archive = storage.get(&storage_path(bundle_id)).await?;
    let job = Arc::clone(docs);
    let id = bundle_id.to_owned();
    let checked = tokio::task::spawn_blocking(move || check(&job, &archive, &id))
        .await
        .map_err(|e| internal(format!("task: {e}")))?;
    drop(claim);
    let (to, outcome) = match checked {
        Ok(()) => ("verified", Outcome::Verified),
        Err(AppError::Validation { message, .. }) => ("refused", Outcome::Refused(message)),
        Err(e) => return Err(e),
    };
    if !docs.repo.set_state(bundle_id, "uploaded", to).await? {
        let now = docs
            .repo
            .bundle(bundle_id)
            .await?
            .map_or_else(String::new, |b| b.state);
        return Ok(Outcome::Skipped(now));
    }
    if let Outcome::Refused(reason) = &outcome {
        tracing::warn!(bundle_id = %bundle_id, reason = %reason, "docs bundle refused");
    } else {
        tracing::info!(bundle_id = %bundle_id, "docs bundle verified");
    }
    Ok(outcome)
}

/// Starts [`verify`] of `bundle_id` in the background; the result goes to the log.
pub fn verify_in_background(
    docs: &Arc<DocsBundles>,
    storage: Arc<dyn StorageBackend>,
    bundle_id: String,
) {
    let docs = Arc::clone(docs);
    tokio::spawn(async move {
        if let Err(e) = verify(&docs, storage.as_ref(), &bundle_id).await {
            tracing::warn!(bundle_id = %bundle_id, error = %e, "docs bundle verify did not finish; it stays uploaded");
        }
    });
}

/// The blocking part: the archive checks, then the search index and its probe.
fn check(docs: &DocsBundles, archive: &[u8], bundle_id: &str) -> Result<(), AppError> {
    let (manifest, _) = check_archive(
        archive,
        docs.cache.dir(),
        bundle_id,
        &vyasa_themes::sanitize_docs_html,
    )?;
    if manifest.page_count == 0 {
        return Err(AppError::validation("docs bundle refused: it has no pages"));
    }
    search_probe(docs, bundle_id)
}

/// Builds (or opens) the search index of the unpacked `bundle_id` and asks it the probe query.
///
/// # Errors
/// A validation error ("docs bundle refused: …") when the index cannot be built or the probe finds nothing; internal
/// when another job is building the index or the corpus cannot be read.
pub(crate) fn search_probe(docs: &DocsBundles, bundle_id: &str) -> Result<(), AppError> {
    docs.search.ensure(&docs.cache, bundle_id)?;
    let index = match docs.search.state(bundle_id) {
        IndexState::Ready => docs.search.get(bundle_id),
        IndexState::Building => {
            return Err(internal(format!(
                "the search index of {bundle_id} is being built by another job"
            )));
        }
        IndexState::Failed | IndexState::Missing => None,
    }
    .ok_or_else(|| {
        AppError::validation("docs bundle refused: its search index could not be built")
    })?;
    let Some(word) = probe_word(docs, bundle_id)? else {
        return Ok(());
    };
    if index.search(&word, 1)?.is_empty() {
        return Err(AppError::validation(format!(
            "docs bundle refused: the search probe {word:?} (the first word of the pages it lists) found nothing"
        )));
    }
    Ok(())
}

/// The probe query, which the index must find: the first word of the pages the search offers (documents in corpus
/// order; in each its title, headings, then body). A page its author marked `noindex` is not in the index, so its
/// words are passed over, and so is a document whose URL is not on this site; `None` when that leaves no document, since
/// such a bundle is valid and has nothing to find. A
/// word is a run of alphanumeric characters, as the index's default tokenizer cuts them, shorter than 40 bytes (the
/// tokenizer's `RemoveLongFilter` drops a token of 40 bytes or more), so a one-letter title (`R 1.0`) probes `r`. Only
/// ASCII letters are lowercased here: `AND`, `OR`, `NOT` and `IN` become plain words the query parser does not read as
/// operators, and other letters are left for the analyzer to lowercase once.
///
/// # Errors
/// A validation error ("docs bundle refused: …") when the offered pages have no word, or a document is of no page of
/// the bundle; internal when the corpus or a page's metadata cannot be read.
pub(crate) fn probe_word(docs: &DocsBundles, bundle_id: &str) -> Result<Option<String>, AppError> {
    let corpus = docs
        .cache
        .dir()
        .join(bundle_id)
        .join("search")
        .join("docs.jsonl");
    let text = std::fs::read_to_string(&corpus)
        .map_err(|e| internal(format!("{}: {e}", corpus.display())))?;
    let pages = docs.cache.index(bundle_id)?;
    let indexed = |w: &&str| !w.is_empty() && w.len() < 40;
    let mut none_offered = true;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(doc) = serde_json::from_str::<serde_json::Value>(line) else {
            none_offered = false;
            continue;
        };
        let path = doc["id"].as_str().unwrap_or_default();
        if !pages.has_page(path) {
            return Err(AppError::validation(format!(
                "docs bundle refused: its search document {path:?} is of no page of the bundle"
            )));
        }
        if !docs.cache.offers_page(bundle_id, path)? {
            continue;
        }
        // Not in the index either (see `DocsSearch::ensure`).
        let url = doc["url"].as_str().unwrap_or_default();
        if vyasa_core::docs_bundles::chrome::site_path(url).is_none() {
            continue;
        }
        none_offered = false;
        let headings = doc["headings"].as_array().into_iter().flatten();
        let fields = std::iter::once(&doc["title"])
            .chain(headings)
            .chain(std::iter::once(&doc["body"]));
        for field in fields.filter_map(serde_json::Value::as_str) {
            if let Some(word) = field.split(|c: char| !c.is_alphanumeric()).find(indexed) {
                return Ok(Some(word.to_ascii_lowercase()));
            }
        }
    }
    if none_offered {
        return Ok(None);
    }
    Err(AppError::validation(
        "docs bundle refused: its search documents have no word to probe",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_test_site::{clean, packed, site, state, uploaded};
    use vyasa_db::repo::NewDocsBundle;

    #[tokio::test]
    async fn a_good_bundle_is_verified_once() {
        let site = site().await;
        let page = clean(
            r#"<h2 id="install">Install</h2><p>Run <a href="/docs/engine/0-3/guides">it</a>.</p>"#,
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("pages/guides.html", page.as_str()),
            ],
            "Getting started",
        );
        uploaded(&site, &id, &archive).await;
        assert_eq!(
            verify(&site.docs, &site.storage, &id)
                .await
                .expect("verify"),
            Outcome::Verified
        );
        assert_eq!(state(&site, &id).await, "verified");
        assert_eq!(
            verify(&site.docs, &site.storage, &id).await.expect("again"),
            Outcome::Skipped("verified".to_owned())
        );
    }

    #[tokio::test]
    async fn html_the_policy_changes_refuses_the_bundle() {
        let site = site().await;
        let (id, archive) = packed(
            &[("pages/_root.html", "<p>x</p><script>alert(1)</script>")],
            "Home",
        );
        uploaded(&site, &id, &archive).await;
        let Outcome::Refused(reason) = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify")
        else {
            panic!("refused expected");
        };
        assert!(reason.contains("pages/_root.html"), "{reason}");
        assert_eq!(state(&site, &id).await, "refused");
    }

    #[tokio::test]
    async fn a_one_letter_title_is_probed_as_it_is_indexed() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let (id, archive) = packed(&[("pages/_root.html", page.as_str())], "R 1.0");
        uploaded(&site, &id, &archive).await;
        assert_eq!(probe_word(&site.docs, &id).ok(), None, "not unpacked yet");
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert_eq!(outcome, Outcome::Verified);
        assert_eq!(
            probe_word(&site.docs, &id).expect("word").as_deref(),
            Some("r")
        );
    }

    #[tokio::test]
    async fn the_probe_falls_back_to_headings_and_body() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let corpus = concat!(
            r#"{"id":"","url":"/docs/engine/0-3","title":"—","headings":["· ·"],"body":"— Body words"}"#,
            "\n"
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("search/docs.jsonl", corpus),
            ],
            "—",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert_eq!(outcome, Outcome::Verified);
        assert_eq!(
            probe_word(&site.docs, &id).expect("word").as_deref(),
            Some("body")
        );
    }

    #[tokio::test]
    async fn a_40_byte_word_or_an_operator_word_is_not_a_failed_probe() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let long = "a".repeat(40);
        let corpus = format!(
            "{}\n",
            serde_json::json!({"id": "", "url": "/docs/engine/0-3", "title": format!("{long} AND"),
                "headings": [], "body": "searchable"})
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("search/docs.jsonl", corpus.as_str()),
            ],
            "—",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert_eq!(outcome, Outcome::Verified);
        assert_eq!(
            probe_word(&site.docs, &id).expect("word").as_deref(),
            Some("and"),
            "the 40-byte token is skipped, the operator word is a plain lowercase term"
        );
    }

    const HIDDEN: &str = r#"{"title":"Page","noindex":true}"#;

    #[tokio::test]
    async fn the_probe_passes_over_a_noindex_page() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let corpus = concat!(
            r#"{"id":"","url":"/docs/engine/0-3","title":"Hidden","headings":[],"body":"hidden"}"#,
            "\n",
            r#"{"id":"guides","url":"/docs/engine/0-3/guides","title":"Guides","headings":[],"body":"text"}"#,
            "\n"
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("pages/_root.json", HIDDEN),
                ("pages/guides.html", page.as_str()),
                ("search/docs.jsonl", corpus),
            ],
            "—",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert_eq!(outcome, Outcome::Verified);
        assert_eq!(
            probe_word(&site.docs, &id).expect("word").as_deref(),
            Some("guides")
        );
    }

    #[tokio::test]
    async fn the_probe_passes_over_an_off_site_document() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let corpus = concat!(
            r#"{"id":"","url":"https://elsewhere.example/docs","title":"Elsewhere","headings":[],"body":"away"}"#,
            "\n",
            r#"{"id":"guides","url":"/docs/engine/0-3/guides","title":"Guides","headings":[],"body":"text"}"#,
            "\n"
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("pages/guides.html", page.as_str()),
                ("search/docs.jsonl", corpus),
            ],
            "—",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert_eq!(outcome, Outcome::Verified);
        assert_eq!(
            probe_word(&site.docs, &id).expect("word").as_deref(),
            Some("guides")
        );
    }

    #[tokio::test]
    async fn a_bundle_of_off_site_documents_only_is_verified_without_a_probe() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let corpus = concat!(
            r#"{"id":"","url":"https://elsewhere.example/docs","title":"Elsewhere","headings":[],"body":"away"}"#,
            "\n"
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("search/docs.jsonl", corpus),
            ],
            "—",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert_eq!(outcome, Outcome::Verified);
        assert_eq!(probe_word(&site.docs, &id).expect("read"), None);
    }

    #[tokio::test]
    async fn a_bundle_of_noindex_pages_only_is_verified_without_a_probe() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("pages/_root.json", HIDDEN),
            ],
            "Hidden",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert_eq!(outcome, Outcome::Verified);
        assert_eq!(probe_word(&site.docs, &id).expect("read"), None);
    }

    #[tokio::test]
    async fn a_search_document_of_no_page_refuses_the_bundle() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let corpus = concat!(
            r#"{"id":"gone","url":"/docs/engine/0-3/gone","title":"Gone","headings":[],"body":"text"}"#,
            "\n"
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("search/docs.jsonl", corpus),
            ],
            "Root",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert!(
            matches!(&outcome, Outcome::Refused(r) if r.contains("gone")),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_corpus_without_a_word_refuses_the_bundle() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let corpus = concat!(
            r#"{"id":"","url":"/docs/engine/0-3","title":"—","headings":[],"body":"— · —"}"#,
            "\n"
        );
        let (id, archive) = packed(
            &[
                ("pages/_root.html", page.as_str()),
                ("search/docs.jsonl", corpus),
            ],
            "—",
        );
        uploaded(&site, &id, &archive).await;
        let outcome = verify(&site.docs, &site.storage, &id)
            .await
            .expect("verify");
        assert!(
            matches!(&outcome, Outcome::Refused(r) if r.contains("probe")),
            "{outcome:?}"
        );
        assert_eq!(state(&site, &id).await, "refused");
    }

    #[tokio::test]
    async fn a_job_waits_for_its_bundle_and_an_unpack_slot() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let (id, archive) = packed(&[("pages/_root.html", page.as_str())], "Root");
        uploaded(&site, &id, &archive).await;
        let held = site.docs.unpacking.claim(&id).await.expect("gate");
        assert!(held.is_some());
        let err = verify(&site.docs, &site.storage, &id)
            .await
            .expect_err("another job holds the bundle");
        assert!(err.to_string().contains("another job"), "{err}");
        assert_eq!(state(&site, &id).await, "uploaded");

        // Every slot taken (the held claim and the rest): a job on another bundle waits before reading its archive.
        let mut others = Vec::new();
        for i in 1..vyasa_core::docs_bundles::warm::PARALLEL {
            let claim = site.docs.unpacking.claim(&format!("{i:064}")).await;
            others.push(claim.expect("gate").expect("claimed"));
        }
        let waiting = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            site.docs.unpacking.claim(&"e".repeat(64)),
        )
        .await;
        assert!(waiting.is_err(), "no slot is free");
        drop((held, others));
        assert_eq!(
            verify(&site.docs, &site.storage, &id)
                .await
                .expect("verify"),
            Outcome::Verified
        );
    }

    #[tokio::test]
    async fn an_archive_missing_from_storage_leaves_it_uploaded() {
        let site = site().await;
        let id = "c".repeat(64);
        site.docs
            .repo
            .insert_bundle(&NewDocsBundle {
                bundle_id: &id,
                product: "engine",
                version: "0.3",
                source_commit: "c",
                page_count: 1,
                bytes: 1,
                state: "uploaded",
            })
            .await
            .expect("row");
        assert!(verify(&site.docs, &site.storage, &id).await.is_err());
        assert_eq!(state(&site, &id).await, "uploaded");
        let unknown = verify(&site.docs, &site.storage, &"d".repeat(64)).await;
        assert!(
            matches!(unknown, Err(AppError::NotFound { .. })),
            "{unknown:?}"
        );
    }
}
