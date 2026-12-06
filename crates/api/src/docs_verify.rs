//! The verify job of an imported docs bundle (docs bundles stage 2b, step 2; design section 5, step 2).
//!
//! Runs off the request, after an import records a bundle as `uploaded`: fetches the stored archive, unpacks and checks
//! it ([`vyasa_core::docs_bundles::verify::check_archive`]: hashes, schema, paths, size bound, and every `pages`/`nav`
//! HTML file a fixed point of [`vyasa_themes::sanitize_docs_html`]), builds its search index and asks it one probe
//! query. All of it passing moves the bundle `uploaded` -> `verified`; a refusal moves it to `refused` and logs the
//! reason (the table has no reason column). Both moves are compare-and-set, so two jobs on one bundle never both
//! decide. An internal error (storage, disk) leaves the bundle `uploaded` for a later run.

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
    let archive = storage.get(&storage_path(bundle_id)).await?;
    let job = Arc::clone(docs);
    let id = bundle_id.to_owned();
    let checked = tokio::task::spawn_blocking(move || check(&job, &archive, &id))
        .await
        .map_err(|e| internal(format!("task: {e}")))?;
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
    let word = probe_word(docs, bundle_id)?;
    if index.search(&word, 1)?.is_empty() {
        return Err(AppError::validation(format!(
            "docs bundle refused: the search probe {word:?} (a word of the first page's title) found nothing"
        )));
    }
    Ok(())
}

/// A word of the first corpus document's title: the probe query, which the index must find.
fn probe_word(docs: &DocsBundles, bundle_id: &str) -> Result<String, AppError> {
    let corpus = docs
        .cache
        .dir()
        .join(bundle_id)
        .join("search")
        .join("docs.jsonl");
    let text = std::fs::read_to_string(&corpus)
        .map_err(|e| internal(format!("{}: {e}", corpus.display())))?;
    let first = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let title = serde_json::from_str::<serde_json::Value>(first)
        .ok()
        .and_then(|v| v["title"].as_str().map(str::to_owned))
        .unwrap_or_default();
    title
        .split(|c: char| !c.is_alphanumeric())
        .find(|w| w.chars().count() >= 2)
        .map(str::to_lowercase)
        .ok_or_else(|| {
            AppError::validation(
                "docs bundle refused: the first search document has no title word to probe",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use vyasa_core::docs_bundles::manifest::{bundle_id_of, FORMAT};
    use vyasa_core::media::storage::LocalFsBackend;
    use vyasa_db::repo::{DocsBundlesRepo, NewDocsBundle};

    /// `files` of `engine/0-3` packed as the builder packs them, with a search corpus of one document per page whose
    /// title is `title`. Returns the bundle id and the archive.
    fn packed(files: &[(&str, &str)], title: &str) -> (String, Vec<u8>) {
        let pages: Vec<&str> = files
            .iter()
            .filter_map(|(p, _)| p.strip_prefix("pages/")?.strip_suffix(".html"))
            .collect();
        let corpus: String = pages
            .iter()
            .map(|p| json!({"id": p, "url": format!("/docs/engine/0-3/{p}"), "title": title, "body": "text"}).to_string() + "\n")
            .collect();
        let mut all: Vec<(String, String)> = files
            .iter()
            .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
            .collect();
        all.push(("search/docs.jsonl".to_owned(), corpus));
        let listed: Vec<Value> = all
            .iter()
            .map(|(p, t)| json!({"path": p, "size": t.len(), "sha256": hex::encode(Sha256::digest(t.as_bytes()))}))
            .collect();
        let page_list: Vec<Value> = pages
            .iter()
            .map(|p| json!({"path": if *p == "_root" { "" } else { p }, "title": p}))
            .collect();
        let total: usize = all.iter().map(|(_, t)| t.len()).sum();
        let mut m = json!({
            "format": FORMAT, "bundle_id": "", "product": "engine", "version": "0.3", "version_slug": "0-3",
            "label": "0.3", "source": {"repo": "r", "ref": "v", "commit": "c"}, "page_count": pages.len(),
            "total_bytes": total, "pages": page_list, "files": listed,
        });
        let id = bundle_id_of(&m).expect("id");
        m["bundle_id"] = json!(id);
        all.push((
            "manifest.json".to_owned(),
            serde_json::to_string(&m).expect("json"),
        ));
        let mut tar = tar::Builder::new(Vec::new());
        for (p, t) in &all {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(t.len() as u64);
            h.set_mode(0o644);
            tar.append_data(&mut h, format!("engine/0-3/{p}"), t.as_bytes())
                .expect("append");
        }
        let tar = tar.into_inner().expect("tar");
        (id, zstd::encode_all(tar.as_slice(), 3).expect("zstd"))
    }

    struct Site {
        _db: vyasa_testkit::TestDb,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
        docs: Arc<DocsBundles>,
        storage: LocalFsBackend,
    }

    async fn site() -> Site {
        let db = vyasa_testkit::TestDb::new().await;
        let cache = tempfile::tempdir().expect("tempdir");
        let store = tempfile::tempdir().expect("tempdir");
        let storage = LocalFsBackend::new(store.path());
        let docs = Arc::new(DocsBundles::new(
            cache.path().to_path_buf(),
            DocsBundlesRepo::new(db.pool().clone()),
        ));
        Site {
            _db: db,
            _dirs: (cache, store),
            docs,
            storage,
        }
    }

    /// Stores and records the archive as an import does.
    async fn uploaded(site: &Site, id: &str, archive: &[u8]) {
        site.storage
            .put(&storage_path(id), archive)
            .await
            .expect("store");
        site.docs
            .repo
            .insert_bundle(&NewDocsBundle {
                bundle_id: id,
                product: "engine",
                version: "0.3",
                source_commit: "c",
                page_count: 1,
                bytes: 1,
                state: "uploaded",
            })
            .await
            .expect("row");
    }

    fn clean(html: &str) -> String {
        vyasa_themes::sanitize_docs_html(html)
    }

    async fn state(site: &Site, id: &str) -> String {
        site.docs
            .repo
            .bundle(id)
            .await
            .expect("db")
            .expect("row")
            .state
    }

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
    async fn a_corpus_without_a_title_word_refuses_the_bundle() {
        let site = site().await;
        let page = clean("<p>x</p>");
        let (id, archive) = packed(&[("pages/_root.html", page.as_str())], "—");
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
