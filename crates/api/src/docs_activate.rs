//! Activation and rollback of a docs channel through the API and `vyasa docs rollback` (docs bundles stage 2b;
//! design section 5, steps 4 and 6).
//!
//! An activation serves a bundle that passed the check (`checked`, or `active`: the roll-forward after a rollback)
//! on the channel of its own version (the manifest's `product/version_slug`; the pages link there), creating the
//! channel on first use. It unpacks the bundle on this node first, so the switch never points a channel at a bundle
//! this node cannot serve. A rollback swaps the channel's active and previous bundles back, after making sure the
//! previous one is unpacked here. Both are one transaction ([`vyasa_db::repo::DocsBundlesRepo`]), and both then
//! purge the edge cache: the render cache follows the channels' counter by itself, but an edge copy of a docs page
//! (and of every other version's page, whose switcher lists this one) would outlive the switch until its TTL. A purge
//! by prefix is not on every CDN plan, so the whole edge is purged; a failed purge is logged, never an error.
//!
//! [`probe_after`] follows an API activation: the live channel is probed ([`crate::docs_probe`]) and switched back to
//! its previous bundle when the probe fails, only while it still serves the probed bundle.

use std::sync::Arc;

use std::future::Future;

use axum::http::StatusCode;
use vyasa_common::AppError;
use vyasa_core::docs_bundles::{activate_unpacked, warm, ActivateRequest};
use vyasa_core::media::storage::StorageBackend;
use vyasa_db::repo::{Activation, ActivationGate};

use crate::cdn::Purger;
use crate::docs_probe::{self, Ask, Probe};
use crate::metrics::Metrics;
use crate::public::docs_bundles::DocsBundles;

/// The channel settings an activation may change (a new channel takes the bundle's label and position 0).
#[derive(Debug, Clone, Default)]
pub struct Settings {
    /// The switcher label.
    pub label: Option<String>,
    /// The switcher position.
    pub position: Option<i32>,
    /// Make the channel its product's latest.
    pub latest: bool,
}

/// What an activation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Activated {
    /// The product.
    pub product: String,
    /// The channel slug (the bundle's version slug).
    pub slug: String,
    /// Whether the channel changed.
    pub activation: Activation,
}

/// Puts `bundle_id` live on the channel of its version.
///
/// # Errors
/// Not found for a bundle that is not recorded; conflict for one that has not passed the check, one still being
/// unpacked on this node, or a frozen channel; the storage, disk or database error otherwise. Nothing changes on
/// any error.
pub async fn activate(
    docs: &Arc<DocsBundles>,
    storage: &dyn StorageBackend,
    cdn: &dyn Purger,
    bundle_id: &str,
    settings: &Settings,
) -> Result<Activated, AppError> {
    let row = docs
        .repo
        .bundle(bundle_id)
        .await?
        .ok_or_else(|| AppError::not_found("docs bundle", bundle_id))?;
    if !matches!(row.state.as_str(), "checked" | "active") {
        return Err(AppError::conflict(format!(
            "docs bundle {bundle_id} is {}; only a bundle that passed the check is served",
            row.state
        )));
    }
    unpacked_here(docs, storage, bundle_id).await?;
    let manifest = docs.cache.index(bundle_id)?.manifest.clone();
    let req = ActivateRequest {
        product: &manifest.product,
        slug: &manifest.version_slug,
        bundle_id,
        label: settings.label.as_deref(),
        position: settings.position,
        latest: settings.latest,
    };
    let activation = activate_unpacked(
        &docs.repo,
        &docs.cache,
        storage,
        &req,
        ActivationGate::Checked,
        &vyasa_themes::sanitize_docs_html,
    )
    .await
    .map_err(|e| match e {
        // The state moved between the read above and the transaction (another node failed it, say).
        AppError::Validation { message, .. } => AppError::conflict(message),
        e => e,
    })?;
    match activation {
        Activation::Activated { .. } => {
            tracing::info!(bundle_id = %bundle_id, channel = %format!("{}/{}", manifest.product, manifest.version_slug), "docs channel activated");
            cdn.purge_all().await;
        }
        // The switcher (label, position, latest) is on every docs page of the product, edge copies included.
        Activation::Updated { .. } => {
            cdn.purge_all().await;
        }
        Activation::Unchanged => {}
    }
    Ok(Activated {
        product: manifest.product,
        slug: manifest.version_slug,
        activation,
    })
}

/// What followed the post-activation probe ([`crate::docs_probe`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterProbe {
    /// The channel serves the bundle.
    Passed(Probe),
    /// The probe failed and the channel serves its previous bundle again, `to`.
    RolledBack {
        /// What the probe found.
        probe: Probe,
        /// The bundle the channel serves now.
        to: String,
    },
    /// The channels changed after the activation committed, before or while it was probed (any activation or
    /// rollback moves their counter, even two that restore the same pair), the call switched nothing, or the channel
    /// no longer served the bundle when the probe began: an answer may have
    /// come from another bundle, so the probe is not judged and nothing is switched back.
    Superseded(Probe),
    /// The probe failed and the channel could not be switched back (`reason`): it has no previous bundle, it was
    /// frozen, or another activation came after this one.
    Kept {
        /// What the probe found.
        probe: Probe,
        /// Why the channel was not switched back.
        reason: String,
    },
}

/// Probes the channel [`activate`] just switched to `bundle_id`, and switches it back when the probe fails: the
/// previous bundle, unpacked here first, and only while the channel still serves `bundle_id`. A failure counts
/// `vyasa_docs_probe_failures_total` and logs at error level. A probe that cannot read the bundle fails.
pub async fn probe_after<G, F>(
    docs: &Arc<DocsBundles>,
    storage: &dyn StorageBackend,
    cdn: &dyn Purger,
    metrics: &Metrics,
    done: &Activated,
    bundle_id: &str,
    get: G,
) -> AfterProbe
where
    G: Fn(Ask) -> F,
    F: Future<Output = (StatusCode, Vec<u8>)>,
{
    let (product, slug) = (done.product.as_str(), done.slug.as_str());
    let channel = format!("{product}/{slug}");
    // The channels' counter as the activation probed committed it (bumped by every write to any channel, so two
    // switches that restore the same pair still move it). `None` when the call switched nothing.
    let activated = match done.activation {
        Activation::Activated { version } => Some(version),
        Activation::Unchanged | Activation::Updated { .. } => None,
    };
    // The channel's counter and (active, previous) pair before and after the probe.
    let start = channel_pair(docs, product, slug).await;
    let probed = docs_probe::probe(docs, product, slug, bundle_id, get).await;
    let end = channel_pair(docs, product, slug).await;
    let probe = match probed {
        Ok(probe) => probe,
        Err(e) => Probe {
            problems: vec![format!("the probe could not run: {e}")],
            ..Probe::default()
        },
    };
    // Judged only when no channel was written since the activation committed (during the purge or the probe) and the
    // channel served `bundle_id` throughout: the counter read before and after the probe must both be the
    // activation's own, so a switch before the first read (two rollbacks that restore the pair included) counts.
    let unchanged = matches!((&start, &end, activated),
        (Ok(s), Ok(e), Some(v)) if s == e && s.0 == v && s.1.0.as_deref() == Some(bundle_id));
    if !unchanged {
        tracing::warn!(channel = %channel, bundle_id = %bundle_id,
            "docs channel changed during the post-activation probe; not judged");
        return AfterProbe::Superseded(probe);
    }
    if probe.passed() {
        return AfterProbe::Passed(probe);
    }
    metrics.inc_docs_probe_failure();
    // Back to the previous bundle of the activation probed, and only that one. An activation with no previous bundle
    // (a channel's first) has nothing to go back to: whatever previous bundle the channel has later came from another
    // switch, which this probe must not undo.
    let Ok((version, (_, Some(to)))) = &start else {
        tracing::error!(channel = %channel, bundle_id = %bundle_id, problems = ?probe.problems,
            "docs post-activation probe failed; the channel had no previous bundle and still serves the bundle");
        return AfterProbe::Kept {
            probe,
            reason: format!("docs channel {channel} had no previous bundle to go back to"),
        };
    };
    // The switch back is also conditional on the activation's counter (equal to the one read at the start), checked
    // under the lock: a switch after the end read (two rollbacks that restore the pair included) makes it a conflict.
    let back = rollback_from(
        docs,
        storage,
        cdn,
        product,
        slug,
        Some(bundle_id),
        Some(to),
        Some(*version),
    )
    .await;
    match back {
        Ok(back) => {
            tracing::error!(channel = %channel, bundle_id = %bundle_id, to = %back.active_bundle,
                problems = ?probe.problems, "docs post-activation probe failed; the channel was switched back");
            AfterProbe::RolledBack {
                probe,
                to: back.active_bundle,
            }
        }
        Err(e) => {
            tracing::error!(channel = %channel, bundle_id = %bundle_id, error = %e,
                problems = ?probe.problems, "docs post-activation probe failed; the channel still serves the bundle");
            AfterProbe::Kept {
                probe,
                reason: e.to_string(),
            }
        }
    }
}

/// What a rollback did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolledBack {
    /// The bundle the channel serves now (its previous bundle before the call).
    pub active_bundle: String,
    /// The bundle it served before the call, now its previous bundle (a roll-forward target).
    pub previous_bundle: Option<String>,
}

/// Switches `product/slug` back to its previous bundle.
///
/// # Errors
/// Not found for an unknown channel; conflict for a frozen channel, one with no previous bundle, or a previous
/// bundle still being unpacked on this node; the storage, disk or database error otherwise. Nothing changes on any
/// error.
pub async fn rollback(
    docs: &Arc<DocsBundles>,
    storage: &dyn StorageBackend,
    cdn: &dyn Purger,
    product: &str,
    slug: &str,
) -> Result<RolledBack, AppError> {
    rollback_from(docs, storage, cdn, product, slug, None, None, None).await
}

/// The channels' counter and the channel's (active, previous) bundles, read in one snapshot.
async fn channel_pair(
    docs: &DocsBundles,
    product: &str,
    slug: &str,
) -> Result<(i64, (Option<String>, Option<String>)), AppError> {
    let (version, channels) = docs.repo.channels_at_version().await?;
    channels
        .into_iter()
        .find(|c| c.product == product && c.slug == slug)
        .map(|c| (version, (c.active_bundle, c.previous_bundle)))
        .ok_or_else(|| AppError::not_found("docs channel", format!("{product}/{slug}")))
}

/// [`rollback`], only while the channel serves `from`, goes back to `to` and the channels' counter is `version` when
/// they are given.
#[expect(
    clippy::too_many_arguments,
    reason = "the three guards of a conditional switch back, each optional"
)]
async fn rollback_from(
    docs: &Arc<DocsBundles>,
    storage: &dyn StorageBackend,
    cdn: &dyn Purger,
    product: &str,
    slug: &str,
    from: Option<&str>,
    to: Option<&str>,
    version: Option<i64>,
) -> Result<RolledBack, AppError> {
    let (_, channels) = docs.repo.channels_at_version().await?;
    let channel = channels
        .into_iter()
        .find(|c| c.product == product && c.slug == slug)
        .ok_or_else(|| AppError::not_found("docs channel", format!("{product}/{slug}")))?;
    if channel.frozen {
        return Err(AppError::conflict(format!(
            "docs channel {product}/{slug} is frozen"
        )));
    }
    if let Some(to) = to {
        if channel.previous_bundle.as_deref() != Some(to) {
            return Err(AppError::conflict(format!(
                "docs channel {product}/{slug} no longer goes back to {to}"
            )));
        }
    }
    let Some(previous) = channel.previous_bundle else {
        return Err(AppError::conflict(format!(
            "docs channel {product}/{slug} has no previous bundle to go back to"
        )));
    };
    unpacked_here(docs, storage, &previous).await?;
    // The repo decides under the channel's row lock, and switches only to the bundle unpacked above.
    let swapped = match version {
        Some(v) => {
            docs.repo
                .rollback_at(product, slug, from, Some(&previous), v)
                .await?
        }
        None => {
            docs.repo
                .rollback_from(product, slug, from, Some(&previous))
                .await?
        }
    };
    let Some((now, previous_bundle)) = swapped else {
        return Err(AppError::conflict(format!(
            "docs channel {product}/{slug} has no previous bundle to go back to"
        )));
    };
    tracing::warn!(channel = %format!("{product}/{slug}"), bundle_id = %now, "docs channel rolled back");
    cdn.purge_all().await;
    Ok(RolledBack {
        active_bundle: now,
        previous_bundle,
    })
}

/// Unpacks `bundle_id` on this node when it is not yet, and refuses while another request is unpacking it.
async fn unpacked_here(
    docs: &DocsBundles,
    storage: &dyn StorageBackend,
    bundle_id: &str,
) -> Result<(), AppError> {
    docs.cache.recheck(bundle_id);
    warm::ensure(bundle_id, storage, &docs.cache, &docs.unpacking).await?;
    if docs.cache.is_unpacked(bundle_id) {
        return Ok(());
    }
    Err(AppError::conflict(format!(
        "docs bundle {bundle_id} is being unpacked on this node; try again in a few seconds"
    )))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::docs_test_site::{clean, packed, site, state, uploaded, Site};

    /// Counts whole-site edge purges.
    #[derive(Default)]
    struct Recorder(AtomicUsize);

    impl Purger for Recorder {
        fn purge<'a>(
            &'a self,
            _urls: Vec<String>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            Box::pin(async { true })
        }

        fn purge_all<'a>(
            &'a self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + 'a>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { true })
        }
    }

    impl Recorder {
        fn count(&self) -> usize {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// A checked `engine/0-3` bundle; `text` makes each one distinct.
    async fn checked(site: &Site, text: &str) -> String {
        let root = clean(&format!("<p>{text}</p>"));
        let (id, archive) = packed(
            &[
                ("pages/_root.html", root.as_str()),
                ("pages/_root.json", r#"{"title":"Root"}"#),
            ],
            "Root",
        );
        uploaded(site, &id, &archive).await;
        assert_eq!(
            crate::docs_verify::verify(&site.docs, &site.storage, &id)
                .await
                .expect("verify"),
            crate::docs_verify::Outcome::Verified
        );
        let report = crate::docs_check::check(&site.docs, &site.storage, &id, true)
            .await
            .expect("check");
        assert_eq!(report.state, "checked");
        id
    }

    fn latest() -> Settings {
        Settings {
            latest: true,
            ..Settings::default()
        }
    }

    async fn channel(site: &Site) -> vyasa_db::repo::DocsChannelRow {
        let (_, channels) = site.docs.repo.channels_at_version().await.expect("db");
        channels.into_iter().next().expect("one channel")
    }

    #[tokio::test]
    async fn a_checked_bundle_goes_live_on_its_own_version_and_rolls_back() {
        let site = site().await;
        let cdn = Recorder::default();
        let a = checked(&site, "first").await;
        let b = checked(&site, "second").await;

        let done = activate(&site.docs, &site.storage, &cdn, &a, &latest())
            .await
            .expect("activate");
        assert_eq!(
            (done.product.as_str(), done.slug.as_str()),
            ("engine", "0-3")
        );
        assert!(matches!(done.activation, Activation::Activated { .. }));
        let c = channel(&site).await;
        assert_eq!((c.label.as_str(), c.latest), ("0.3", true));
        assert_eq!(cdn.count(), 1, "the edge is purged on a switch");
        let again = activate(&site.docs, &site.storage, &cdn, &a, &Settings::default())
            .await
            .expect("again");
        assert_eq!(again.activation, Activation::Unchanged);
        assert_eq!(cdn.count(), 1, "no switch, no purge");
        let renamed = Settings {
            label: Some("Stable".to_owned()),
            ..Settings::default()
        };
        let updated = activate(&site.docs, &site.storage, &cdn, &a, &renamed)
            .await
            .expect("settings");
        assert!(
            matches!(updated.activation, Activation::Updated { label: true, .. }),
            "{:?}",
            updated.activation
        );
        assert_eq!(
            cdn.count(),
            2,
            "a settings change purges: the switcher is on every page"
        );

        activate(&site.docs, &site.storage, &cdn, &b, &Settings::default())
            .await
            .expect("second");
        let c = channel(&site).await;
        assert_eq!(c.active_bundle.as_deref(), Some(b.as_str()));
        assert_eq!(c.previous_bundle.as_deref(), Some(a.as_str()));

        // The previous bundle is unpacked again first when this node lost it.
        std::fs::remove_dir_all(site.docs.cache.dir().join(&a)).expect("drop a");
        let back = rollback(&site.docs, &site.storage, &cdn, "engine", "0-3")
            .await
            .expect("rollback");
        assert_eq!(
            back,
            RolledBack {
                active_bundle: a.clone(),
                previous_bundle: Some(b.clone()),
            }
        );
        assert!(site.docs.cache.is_unpacked(&a));
        assert!(
            site.docs
                .cache
                .dir()
                .join(&a)
                .join("manifest.json")
                .is_file(),
            "the lost bundle is unpacked again on disk, not only remembered"
        );
        assert!(
            matches!(
                site.docs.cache.lookup(&a, "").expect("the root page reads"),
                vyasa_core::docs_bundles::Lookup::Page(_)
            ),
            "the rolled-back bundle serves its pages"
        );
        assert_eq!(cdn.count(), 4);
        // The bundle rolled away from stays servable: the roll-forward.
        assert_eq!(state(&site, &b).await, "active");
        let forward = activate(&site.docs, &site.storage, &cdn, &b, &Settings::default())
            .await
            .expect("forward");
        assert!(matches!(forward.activation, Activation::Activated { .. }));
    }

    #[tokio::test]
    async fn only_a_checked_bundle_is_activated() {
        let site = site().await;
        let cdn = Recorder::default();
        let root = clean("<p>r</p>");
        let (id, archive) = packed(
            &[
                ("pages/_root.html", root.as_str()),
                ("pages/_root.json", r#"{"title":"Root"}"#),
            ],
            "Root",
        );
        uploaded(&site, &id, &archive).await;
        let err = activate(&site.docs, &site.storage, &cdn, &id, &latest())
            .await
            .expect_err("uploaded");
        assert!(matches!(err, AppError::Conflict { .. }), "{err}");
        assert!(err.to_string().contains("passed the check"), "{err}");
        let err = activate(&site.docs, &site.storage, &cdn, &"a".repeat(64), &latest())
            .await
            .expect_err("unknown");
        assert!(matches!(err, AppError::NotFound { .. }), "{err}");
        let (_, channels) = site.docs.repo.channels_at_version().await.expect("db");
        assert!(channels.is_empty(), "nothing created");
        assert_eq!(cdn.count(), 0);
    }

    #[tokio::test]
    async fn a_rollback_needs_a_previous_bundle_and_an_unfrozen_channel() {
        let site = site().await;
        let cdn = Recorder::default();
        let err = rollback(&site.docs, &site.storage, &cdn, "engine", "0-3")
            .await
            .expect_err("no channel");
        assert!(matches!(err, AppError::NotFound { .. }), "{err}");
        let a = checked(&site, "first").await;
        activate(&site.docs, &site.storage, &cdn, &a, &latest())
            .await
            .expect("activate");
        let err = rollback(&site.docs, &site.storage, &cdn, "engine", "0-3")
            .await
            .expect_err("no previous");
        assert!(err.to_string().contains("no previous bundle"), "{err}");
        let b = checked(&site, "second").await;
        activate(&site.docs, &site.storage, &cdn, &b, &Settings::default())
            .await
            .expect("second");
        assert!(site
            .docs
            .repo
            .set_frozen("engine", "0-3", true)
            .await
            .expect("freeze"));
        let err = rollback(&site.docs, &site.storage, &cdn, "engine", "0-3")
            .await
            .expect_err("frozen");
        assert!(err.to_string().contains("frozen"), "{err}");
        assert_eq!(
            channel(&site).await.active_bundle.as_deref(),
            Some(b.as_str())
        );
        assert_eq!(cdn.count(), 2, "only the two activations purged");
    }

    /// Answers every live address as a healthy channel does; a page under `broken` answers `status`.
    fn answer(
        broken: &'static str,
        status: StatusCode,
    ) -> impl Fn(Ask) -> std::future::Ready<(StatusCode, Vec<u8>)> {
        move |ask| {
            std::future::ready(match ask {
                Ask::Page(p) if p == broken => (status, Vec::new()),
                Ask::Page(_) => (StatusCode::OK, Vec::new()),
                Ask::Search(_) => (StatusCode::OK, br#"{"results":[{"url":"/"}]}"#.to_vec()),
            })
        }
    }

    #[tokio::test]
    async fn a_failed_probe_switches_back_and_counts_once() {
        let site = site().await;
        let cdn = Recorder::default();
        let metrics = Metrics::new();
        let a = checked(&site, "first").await;
        let b = checked(&site, "second").await;
        let first = activate(&site.docs, &site.storage, &cdn, &a, &latest())
            .await
            .expect("first");
        let after = probe_after(
            &site.docs,
            &site.storage,
            &cdn,
            &metrics,
            &first,
            &a,
            answer("-", StatusCode::OK),
        )
        .await;
        let AfterProbe::Passed(probe) = after else {
            panic!("passes: {after:?}");
        };
        assert_eq!((probe.pages, probe.search), (1, true));
        assert_eq!(metrics.docs_probe_failures(), 0);

        let second = activate(&site.docs, &site.storage, &cdn, &b, &Settings::default())
            .await
            .expect("second");
        let after = probe_after(
            &site.docs,
            &site.storage,
            &cdn,
            &metrics,
            &second,
            &b,
            answer("", StatusCode::INTERNAL_SERVER_ERROR),
        )
        .await;
        let AfterProbe::RolledBack { probe, to } = after else {
            panic!("rolls back: {after:?}");
        };
        assert_eq!(to, a);
        assert_eq!(
            probe.problems,
            vec!["/docs/engine/0-3 answered 500".to_owned()]
        );
        assert_eq!(metrics.docs_probe_failures(), 1);
        let c = channel(&site).await;
        assert_eq!(c.active_bundle.as_deref(), Some(a.as_str()));
        assert_eq!(c.previous_bundle.as_deref(), Some(b.as_str()));
        assert_eq!(cdn.count(), 3, "two switches and the switch back");
    }

    #[tokio::test]
    async fn a_failed_probe_keeps_a_first_bundle_and_a_late_probe_is_not_judged() {
        let site = site().await;
        let cdn = Recorder::default();
        let metrics = Metrics::new();
        let a = checked(&site, "first").await;
        let b = checked(&site, "second").await;
        let first = activate(&site.docs, &site.storage, &cdn, &a, &latest())
            .await
            .expect("first");
        let after = probe_after(
            &site.docs,
            &site.storage,
            &cdn,
            &metrics,
            &first,
            &a,
            answer("", StatusCode::NOT_FOUND),
        )
        .await;
        let AfterProbe::Kept { reason, .. } = after else {
            panic!("kept: {after:?}");
        };
        assert!(reason.contains("no previous bundle"), "{reason}");

        // A probe of `a` that starts after `b` went live (during the purge, say) is not judged: the channel stays on
        // `b`, and no failure is counted for a bundle already replaced.
        activate(&site.docs, &site.storage, &cdn, &b, &Settings::default())
            .await
            .expect("second");
        let after = probe_after(
            &site.docs,
            &site.storage,
            &cdn,
            &metrics,
            &first,
            &a,
            answer("-", StatusCode::OK),
        )
        .await;
        let AfterProbe::Superseded(probe) = after else {
            panic!("superseded: {after:?}");
        };
        assert!(
            probe.problems[0].contains(&format!("is served from bundle {b}")),
            "{probe:?}"
        );
        assert_eq!(
            channel(&site).await.active_bundle.as_deref(),
            Some(b.as_str())
        );
        assert_eq!(
            metrics.docs_probe_failures(),
            1,
            "only the first probe counted"
        );
    }

    #[tokio::test]
    async fn two_rollbacks_before_the_probe_restore_the_pair_and_it_is_not_judged() {
        let site = site().await;
        let cdn = Recorder::default();
        let metrics = Metrics::new();
        let a = checked(&site, "first").await;
        let b = checked(&site, "second").await;
        activate(&site.docs, &site.storage, &cdn, &a, &latest())
            .await
            .expect("first");
        let second = activate(&site.docs, &site.storage, &cdn, &b, &Settings::default())
            .await
            .expect("second");
        // During the purge, before the probe's first read: back to `a`, then back to `b`. The pair is `(b, a)` again,
        // but the channel now serves `b` from the later rollback, which a failed probe must not undo.
        for to in [&a, &b] {
            let back = rollback(&site.docs, &site.storage, &cdn, "engine", "0-3")
                .await
                .expect("rollback");
            assert_eq!(&back.active_bundle, to);
        }
        let after = probe_after(
            &site.docs,
            &site.storage,
            &cdn,
            &metrics,
            &second,
            &b,
            answer("", StatusCode::INTERNAL_SERVER_ERROR),
        )
        .await;
        assert!(matches!(after, AfterProbe::Superseded(_)), "{after:?}");
        let c = channel(&site).await;
        assert_eq!(
            (c.active_bundle.as_deref(), c.previous_bundle.as_deref()),
            (Some(b.as_str()), Some(a.as_str()))
        );
        assert_eq!(metrics.docs_probe_failures(), 0);
    }

    #[tokio::test]
    async fn a_channel_that_changes_during_the_probe_is_not_judged() {
        let site = site().await;
        let cdn = Recorder::default();
        let metrics = Metrics::new();
        let a = checked(&site, "first").await;
        let b = checked(&site, "second").await;
        let old = checked(&site, "zero").await;
        activate(&site.docs, &site.storage, &cdn, &old, &latest())
            .await
            .expect("zero");
        let first = activate(&site.docs, &site.storage, &cdn, &a, &Settings::default())
            .await
            .expect("first");
        // While `a` is probed, `b` goes live and is switched back to `a`: the channel serves `a` again at the end,
        // but an answer may have come from `b`.
        let repo = site.docs.repo.clone();
        let (a2, b2) = (a.clone(), b.clone());
        let moved = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let get = move |_ask: Ask| {
            let (repo, a, b, moved) = (repo.clone(), a2.clone(), b2.clone(), Arc::clone(&moved));
            async move {
                if !moved.swap(true, Ordering::SeqCst) {
                    repo.activate("engine", "0-3", &b, ActivationGate::Checked)
                        .await
                        .expect("b");
                    repo.rollback_from("engine", "0-3", Some(&b), Some(&a))
                        .await
                        .expect("back to a");
                }
                (StatusCode::OK, br#"{"results":[{"url":"/"}]}"#.to_vec())
            }
        };
        let after = probe_after(&site.docs, &site.storage, &cdn, &metrics, &first, &a, get).await;
        assert!(matches!(after, AfterProbe::Superseded(_)), "{after:?}");
        let c = channel(&site).await;
        assert_eq!(
            c.active_bundle.as_deref(),
            Some(a.as_str()),
            "nothing switched back"
        );
        assert_eq!(c.previous_bundle.as_deref(), Some(b.as_str()));
        assert_eq!(metrics.docs_probe_failures(), 0, "not judged, not counted");
    }

    #[tokio::test]
    async fn two_rollbacks_that_restore_the_pair_during_the_probe_are_seen() {
        let site = site().await;
        let cdn = Recorder::default();
        let metrics = Metrics::new();
        let a = checked(&site, "first").await;
        let b = checked(&site, "second").await;
        activate(&site.docs, &site.storage, &cdn, &b, &latest())
            .await
            .expect("b");
        let done = activate(&site.docs, &site.storage, &cdn, &a, &Settings::default())
            .await
            .expect("a");
        // (A, B) -> rollback (B, A) -> rollback (A, B) while A is probed: the same pair at both ends.
        let repo = site.docs.repo.clone();
        let (a2, b2) = (a.clone(), b.clone());
        let moved = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let get = move |_ask: Ask| {
            let (repo, a, b, moved) = (repo.clone(), a2.clone(), b2.clone(), Arc::clone(&moved));
            async move {
                if !moved.swap(true, Ordering::SeqCst) {
                    repo.rollback_from("engine", "0-3", Some(&a), Some(&b))
                        .await
                        .expect("to b");
                    repo.rollback_from("engine", "0-3", Some(&b), Some(&a))
                        .await
                        .expect("back to a");
                }
                (StatusCode::INTERNAL_SERVER_ERROR, Vec::new())
            }
        };
        let after = probe_after(&site.docs, &site.storage, &cdn, &metrics, &done, &a, get).await;
        assert!(matches!(after, AfterProbe::Superseded(_)), "{after:?}");
        let c = channel(&site).await;
        assert_eq!(
            (c.active_bundle.as_deref(), c.previous_bundle.as_deref()),
            (Some(a.as_str()), Some(b.as_str())),
            "nothing switched back"
        );
        assert_eq!(metrics.docs_probe_failures(), 0);
    }
}
