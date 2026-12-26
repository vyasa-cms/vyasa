//! The check of a verified docs bundle, the gate before a channel serves it (docs bundles stage 2b; design section
//! 5, step 3).
//!
//! Run by `POST /api/v1/docs/bundles/{bundle_id}/check`. It reads the bundle as its preview serves it, from this
//! node's cache: every page opens and every link into its version resolves
//! ([`vyasa_core::docs_bundles::check::crawl`]), and its search index answers the probe query
//! ([`crate::docs_verify::search_probe`]). The bundle then moves `verified` -> `checked` when nothing was found and
//! `verified` -> `failed` otherwise, compare-and-set as the verify job does. Before the crawl, page count and total
//! size must be within 10% of the bundle the channel of its version serves now, unless forced: a bundle outside that
//! is refused with a conflict and stays `verified`, so the same bundle can be checked again with `force` once someone
//! has looked at why it shrank or grew. A storage or disk error also leaves it `verified`.
//!
//! An external checker (`web-s1/docs-plain-check`) can crawl the preview over HTTP with a preview token as well; this
//! route is the one that records the outcome.

use std::sync::Arc;

use vyasa_common::AppError;
use vyasa_core::docs_bundles::check::{crawl, size_within, summary, Crawl};
use vyasa_core::docs_bundles::warm;
use vyasa_core::media::storage::StorageBackend;

use crate::public::docs_bundles::DocsBundles;

/// What a check did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The bundle's state after the call.
    pub state: String,
    /// False when the bundle had already passed (`checked` or `active`) or another check decided first: nothing ran
    /// or nothing was recorded.
    pub ran: bool,
    /// What the crawl found (empty when it did not run).
    pub crawl: Crawl,
}

/// Checks `bundle_id`, which `storage` holds and `docs.repo` records.
///
/// # Errors
/// Not found for a bundle that is not recorded; conflict for a bundle that is not `verified` (and has not passed),
/// one still being unpacked, or one outside the 10% size gate without `force`; the storage, disk or database error
/// otherwise. The bundle stays `verified` on every error.
pub async fn check(
    docs: &Arc<DocsBundles>,
    storage: &dyn StorageBackend,
    bundle_id: &str,
    force: bool,
) -> Result<Report, AppError> {
    let row = docs
        .repo
        .bundle(bundle_id)
        .await?
        .ok_or_else(|| AppError::not_found("docs bundle", bundle_id))?;
    if matches!(row.state.as_str(), "checked" | "active") {
        return Ok(Report {
            state: row.state,
            ran: false,
            crawl: Crawl::default(),
        });
    }
    if row.state != "verified" {
        return Err(AppError::conflict(format!(
            "docs bundle {bundle_id} is {}; only a verified bundle is checked",
            row.state
        )));
    }
    warm::ensure(bundle_id, storage, &docs.cache, &docs.unpacking).await?;
    if !docs.cache.is_unpacked(bundle_id) {
        return Err(AppError::conflict(format!(
            "docs bundle {bundle_id} is being unpacked on this node; check it again in a few seconds"
        )));
    }
    let manifest = docs.cache.index(bundle_id)?.manifest.clone();
    if !force {
        size_gate(docs, bundle_id, &manifest).await?;
    }
    let job = Arc::clone(docs);
    let id = bundle_id.to_owned();
    let found = tokio::task::spawn_blocking(move || crawl_and_probe(&job, &id))
        .await
        .map_err(|e| AppError::internal_msg(format!("docs bundle check task: {e}")))??;
    let to = if found.problem_count == 0 {
        "checked"
    } else {
        "failed"
    };
    if !docs.repo.set_state(bundle_id, "verified", to).await? {
        let now = docs
            .repo
            .bundle(bundle_id)
            .await?
            .map_or_else(String::new, |b| b.state);
        return Ok(Report {
            state: now,
            ran: false,
            crawl: found,
        });
    }
    if to == "failed" {
        tracing::warn!(bundle_id = %bundle_id, problems = found.problem_count, reason = %summary(&found), "docs bundle failed its check");
    } else {
        tracing::info!(bundle_id = %bundle_id, pages = found.pages, links = found.links, "docs bundle checked");
    }
    Ok(Report {
        state: to.to_owned(),
        ran: true,
        crawl: found,
    })
}

/// Refuses a bundle whose page count or size is more than 10% from the bundle its version's channel serves now. A
/// channel that does not exist or serves nothing yet (or serves this bundle) has nothing to compare with.
async fn size_gate(
    docs: &DocsBundles,
    bundle_id: &str,
    manifest: &vyasa_core::docs_bundles::Header,
) -> Result<(), AppError> {
    let (_, channels) = docs.repo.channels_at_version().await?;
    let active = channels
        .iter()
        .find(|c| c.product == manifest.product && c.slug == manifest.version_slug)
        .and_then(|c| c.active_bundle.clone())
        .filter(|a| a != bundle_id);
    let Some(active) = active else {
        return Ok(());
    };
    let Some(old) = docs.repo.bundle(&active).await? else {
        return Ok(());
    };
    let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let (pages, bytes) = (count(manifest.page_count), count(manifest.total_bytes));
    if size_within(pages, bytes, old.page_count, old.bytes) {
        return Ok(());
    }
    Err(AppError::conflict(format!(
        "docs bundle {bundle_id} has {pages} pages and {bytes} bytes; {}/{} serves {active} with {} pages and {} \
         bytes, more than 10% apart: check it again with force=true once the change is meant",
        manifest.product, manifest.version_slug, old.page_count, old.bytes
    )))
}

/// The blocking part: the crawl, then the search probe, whose refusal is one more problem.
fn crawl_and_probe(docs: &DocsBundles, bundle_id: &str) -> Result<Crawl, AppError> {
    let mut found = crawl(&docs.cache, bundle_id)?;
    match crate::docs_verify::search_probe(docs, bundle_id) {
        Ok(()) => {}
        Err(AppError::Validation { message, .. }) => {
            let reason = message
                .strip_prefix("docs bundle refused: ")
                .unwrap_or(&message);
            found.problem(format!("search: {reason}"));
        }
        Err(e) => return Err(e),
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_test_site::{clean, packed, site, state, uploaded, Site};
    use vyasa_db::repo::ActivationGate;

    /// A bundle of `engine/0-3` with a root and a guides page, the root linking to `link`.
    fn bundle(link: &str, extra: usize) -> (String, Vec<u8>) {
        let root = clean(&format!(r#"<p>See <a href="{link}">the guide</a>.</p>"#));
        let guides = clean("<p>Guide</p>");
        let mut files = vec![
            ("pages/_root.html".to_owned(), root),
            (
                "pages/_root.json".to_owned(),
                r#"{"title":"Root"}"#.to_owned(),
            ),
            ("pages/guides.html".to_owned(), guides.clone()),
            (
                "pages/guides.json".to_owned(),
                r#"{"title":"Guides"}"#.to_owned(),
            ),
        ];
        for i in 0..extra {
            files.push((format!("pages/p{i}.html"), guides.clone()));
            files.push((format!("pages/p{i}.json"), r#"{"title":"P"}"#.to_owned()));
        }
        let refs: Vec<(&str, &str)> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        packed(&refs, "Getting started")
    }

    async fn verified(site: &Site, link: &str, extra: usize) -> String {
        let (id, archive) = bundle(link, extra);
        uploaded(site, &id, &archive).await;
        assert_eq!(
            crate::docs_verify::verify(&site.docs, &site.storage, &id)
                .await
                .expect("verify"),
            crate::docs_verify::Outcome::Verified
        );
        id
    }

    #[tokio::test]
    async fn a_whole_bundle_is_checked_once() {
        let site = site().await;
        let id = verified(&site, "/docs/engine/0-3/guides", 0).await;
        let report = check(&site.docs, &site.storage, &id, false)
            .await
            .expect("check");
        assert!(report.ran);
        assert_eq!(report.state, "checked");
        assert_eq!((report.crawl.pages, report.crawl.links), (2, 1));
        assert_eq!(state(&site, &id).await, "checked");
        let row = site.docs.repo.bundle(&id).await.expect("db").expect("row");
        assert!(row.checked_at.is_some(), "the check time is recorded");
        let again = check(&site.docs, &site.storage, &id, false)
            .await
            .expect("again");
        assert_eq!((again.ran, again.state.as_str()), (false, "checked"));
    }

    #[tokio::test]
    async fn a_broken_link_fails_the_bundle_for_good() {
        let site = site().await;
        let id = verified(&site, "/docs/engine/0-3/nope", 0).await;
        let report = check(&site.docs, &site.storage, &id, false)
            .await
            .expect("check");
        assert_eq!(report.state, "failed");
        assert_eq!(
            report.crawl.problems,
            vec!["page /: link /docs/engine/0-3/nope does not resolve"]
        );
        let err = check(&site.docs, &site.storage, &id, true)
            .await
            .expect_err("failed is final");
        assert!(matches!(err, AppError::Conflict { .. }), "{err}");
        site.docs
            .repo
            .upsert_channel("engine", "0-3", "0.3", 0, true)
            .await
            .expect("channel");
        let err = site
            .docs
            .repo
            .activate("engine", "0-3", &id, ActivationGate::Force)
            .await
            .expect_err("never served");
        assert!(err.to_string().contains("is failed"), "{err}");
    }

    #[tokio::test]
    async fn a_bundle_far_from_the_active_size_needs_force_and_stays_verified() {
        let site = site().await;
        let active = verified(&site, "/docs/engine/0-3/guides", 0).await;
        site.docs
            .repo
            .upsert_channel("engine", "0-3", "0.3", 0, true)
            .await
            .expect("channel");
        site.docs
            .repo
            .activate("engine", "0-3", &active, ActivationGate::Force)
            .await
            .expect("active");
        let id = verified(&site, "/docs/engine/0-3/guides", 3).await;
        let err = check(&site.docs, &site.storage, &id, false)
            .await
            .expect_err("10% gate");
        assert!(err.to_string().contains("more than 10% apart"), "{err}");
        assert_eq!(state(&site, &id).await, "verified");
        let report = check(&site.docs, &site.storage, &id, true)
            .await
            .expect("forced");
        assert_eq!(report.state, "checked");
    }

    #[tokio::test]
    async fn only_a_verified_bundle_is_checked() {
        let site = site().await;
        let (id, archive) = bundle("/docs/engine/0-3/guides", 0);
        uploaded(&site, &id, &archive).await;
        let err = check(&site.docs, &site.storage, &id, false)
            .await
            .expect_err("uploaded");
        assert!(err.to_string().contains("only a verified bundle"), "{err}");
        let err = check(&site.docs, &site.storage, &"a".repeat(64), false)
            .await
            .expect_err("unknown");
        assert!(matches!(err, AppError::NotFound { .. }), "{err}");
    }
}
