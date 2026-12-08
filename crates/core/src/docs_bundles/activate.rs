//! Point a channel at a bundle already unpacked in this node's cache: `vyasa docs activate` (docs bundles stage 2a)
//! and the API's activate route (stage 2b).
//!
//! With [`ActivationGate::Force`] (the CLI) a bundle that reached the cache by [`super::warm::ensure`] or by an
//! operator unpacking it first has its HTML checked against the site's sanitizer ([`super::verify::check_html`], as
//! verify does), so a bundle that never passed it is not served (design section 5, step 2); it is then recorded
//! (state `verified`) when the site does not hold it yet, or moved from `uploaded` to `verified`; with [`ActivationGate::Checked`] (the API) it must already be recorded and have passed the check. Either
//! way the channel is created when it does not exist, and the bundle is activated in one transaction
//! ([`DocsBundlesRepo::activate`]). The channel slug must be
//! the bundle's `version_slug`: the pages link to `/docs/<product>/<version_slug>/…`, so another slug would break
//! every internal link.

use std::sync::Arc;

use vyasa_common::AppError;
use vyasa_db::repo::{Activation, ActivationGate, DocsBundlesRepo, NewDocsBundle};

use super::cache::{Cache, Index};
use super::manifest::Manifest;

/// What to activate.
#[derive(Debug, Clone)]
pub struct ActivateRequest<'a> {
    /// The product (`engine`).
    pub product: &'a str,
    /// The channel slug; must equal the bundle's `version_slug`.
    pub slug: &'a str,
    /// The unpacked bundle.
    pub bundle_id: &'a str,
    /// The switcher label; for a new channel the bundle's suggested label (or its version) when not given.
    pub label: Option<&'a str>,
    /// The switcher position; 0 for a new channel when not given.
    pub position: Option<i32>,
    /// Mark the channel as the product's latest (the target of `/docs/<product>`).
    pub latest: bool,
}

/// Checks that `req.bundle_id` is unpacked in `cache` and fits the channel, and returns its index.
///
/// # Errors
/// Not found when the bundle is not unpacked here; validation when it is for another product or another version
/// slug.
pub fn check_unpacked(cache: &Cache, req: &ActivateRequest<'_>) -> Result<Arc<Index>, AppError> {
    if !cache.is_unpacked(req.bundle_id) {
        return Err(AppError::not_found(
            "unpacked docs bundle",
            format!("{} in {}", req.bundle_id, cache.dir().display()),
        ));
    }
    // Serving reads the manifest without recomputing its id; an activation does, so a manifest changed after the
    // unpack is refused here.
    let path = cache.dir().join(req.bundle_id).join("manifest.json");
    let bytes = std::fs::read(&path)
        .map_err(|e| AppError::internal_msg(format!("docs cache: {}: {e}", path.display())))?;
    let m = Manifest::parse(&bytes)?;
    if m.bundle_id != req.bundle_id {
        return Err(AppError::validation(format!(
            "the bundle folder {} holds bundle {}",
            req.bundle_id, m.bundle_id
        )));
    }
    if m.product != req.product {
        return Err(AppError::validation(format!(
            "bundle {} is for product {}, not {}",
            req.bundle_id, m.product, req.product
        )));
    }
    if m.version_slug != req.slug {
        return Err(AppError::validation(format!(
            "bundle {} is version {} (slug {}); its pages link to /docs/{}/{}/, so it cannot serve channel {}",
            req.bundle_id, m.version, m.version_slug, m.product, m.version_slug, req.slug
        )));
    }
    cache.index(req.bundle_id)
}

/// Checks the unpacked bundle's HTML with `sanitize` and records it (with [`ActivationGate::Force`] only), creates
/// or updates the channel, and activates the bundle on it under `gate`.
///
/// `sanitize` is the site's docs sanitizer (`vyasa_themes::sanitize_docs_html`); it is run only under
/// [`ActivationGate::Force`]: under [`ActivationGate::Checked`] the bundle passed it in verify, before the check.
///
/// # Errors
/// The errors of [`check_unpacked`] and of [`DocsBundlesRepo::activate`] (a frozen channel is a conflict; a bundle
/// `gate` does not accept is a validation error, and so, under [`ActivationGate::Checked`], is one the site does
/// not hold). Under [`ActivationGate::Force`], a validation error when a page is not a fixed point of `sanitize`.
pub async fn activate_unpacked(
    repo: &DocsBundlesRepo,
    cache: &Cache,
    req: &ActivateRequest<'_>,
    gate: ActivationGate,
    sanitize: &(dyn Fn(&str) -> String + Sync),
) -> Result<Activation, AppError> {
    let index = check_unpacked(cache, req)?;
    let m = &index.manifest;
    if gate == ActivationGate::Force {
        // Whatever put the files in the cache (warm, an operator, a verify that stopped between the unpack and its
        // HTML check), nothing is served that the sanitizer would change.
        super::verify::check_html(&cache.dir().join(req.bundle_id), sanitize)?;
        let count = |n: u64, what: &str| {
            i64::try_from(n)
                .map_err(|_| AppError::validation(format!("bundle {what} {n} is too large")))
        };
        repo.insert_bundle(&NewDocsBundle {
            bundle_id: req.bundle_id,
            product: &m.product,
            version: &m.version,
            source_commit: &m.source.commit,
            page_count: count(m.page_count, "page count")?,
            bytes: count(m.total_bytes, "size")?,
            state: "verified",
        })
        .await?;
        // An import whose verify did not finish left it `uploaded`; its HTML has now passed, which is what
        // `verified` means. Compare-and-set: any other state is left as it is for the repo to judge.
        repo.set_state(req.bundle_id, "uploaded", "verified")
            .await?;
    } else {
        // Refuse before the channel is created or relabelled.
        let state = repo.bundle(req.bundle_id).await?.map(|b| b.state);
        if !matches!(state.as_deref(), Some("checked" | "active")) {
            return Err(AppError::validation(format!(
                "bundle {} is {}; it must pass the check before it is served",
                req.bundle_id,
                state.as_deref().unwrap_or("not recorded")
            )));
        }
    }
    let (_, channels) = repo.channels_at_version().await?;
    let existing = channels
        .iter()
        .find(|c| c.product == req.product && c.slug == req.slug);
    if existing.is_some_and(|c| c.frozen && c.active_bundle.as_deref() != Some(req.bundle_id)) {
        // Refuse before touching the channel's label or latest mark.
        return Err(AppError::conflict(format!(
            "docs channel {}/{} is frozen",
            req.product, req.slug
        )));
    }
    let changes = req.label.is_some() || req.position.is_some() || req.latest;
    match existing {
        None => {
            let fallback = if m.label.is_empty() {
                &m.version
            } else {
                &m.label
            };
            repo.upsert_channel(
                req.product,
                req.slug,
                req.label.unwrap_or(fallback),
                req.position.unwrap_or(0),
                req.latest,
            )
            .await?;
        }
        Some(c) if changes => {
            repo.upsert_channel(
                req.product,
                req.slug,
                req.label.unwrap_or(&c.label),
                req.position.unwrap_or(c.position),
                req.latest || c.latest,
            )
            .await?;
        }
        Some(_) => {}
    }
    repo.activate(req.product, req.slug, req.bundle_id, gate)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_bundles::test_bundle::bundle;
    use crate::docs_bundles::unpack::unpack;

    const FILES: &[(&str, &str)] = &[
        ("pages/_root.html", "<p>root</p>"),
        ("pages/_root.json", r#"{"title":"Root"}"#),
    ];

    fn req<'a>(product: &'a str, slug: &'a str, id: &'a str) -> ActivateRequest<'a> {
        ActivateRequest {
            product,
            slug,
            bundle_id: id,
            label: None,
            position: None,
            latest: false,
        }
    }

    fn unpacked() -> (tempfile::TempDir, Cache, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let (id, bytes) = bundle("0-3", FILES);
        unpack(bytes.as_slice(), dir.path(), Some(&id)).expect("unpacks");
        let cache = Cache::new(dir.path());
        (dir, cache, id)
    }

    #[test]
    fn an_unpacked_bundle_fits_its_own_channel() {
        let (_d, cache, id) = unpacked();
        let index = check_unpacked(&cache, &req("engine", "0-3", &id)).expect("fits");
        assert_eq!(index.manifest.version, "0.3");
    }

    #[test]
    fn a_manifest_changed_after_the_unpack_is_refused() {
        let (_d, cache, id) = unpacked();
        let path = cache.dir().join(&id).join("manifest.json");
        let text = std::fs::read_to_string(&path).expect("read");
        let changed = text.replace("0-3", "0-4");
        assert_ne!(text, changed);
        std::fs::write(&path, changed).expect("write");
        let err = check_unpacked(&cache, &req("engine", "0-4", &id)).expect_err("changed");
        assert!(err.to_string().contains("bundle_id"), "{err}");
    }

    #[test]
    fn a_bundle_not_unpacked_is_not_found() {
        let (_d, cache, _) = unpacked();
        let other = "a".repeat(64);
        let err = check_unpacked(&cache, &req("engine", "0-3", &other)).expect_err("missing");
        assert!(matches!(err, AppError::NotFound { .. }), "{err}");
        let err = check_unpacked(&cache, &req("engine", "0-3", "../x")).expect_err("malformed");
        assert!(matches!(err, AppError::NotFound { .. }), "{err}");
    }

    #[test]
    fn another_product_or_slug_is_refused() {
        let (_d, cache, id) = unpacked();
        let err = check_unpacked(&cache, &req("platform", "0-3", &id)).expect_err("product");
        assert!(err.to_string().contains("not platform"), "{err}");
        let err = check_unpacked(&cache, &req("engine", "latest", &id)).expect_err("slug");
        assert!(err.to_string().contains("channel latest"), "{err}");
    }

    #[test]
    fn a_folder_holding_another_bundle_is_refused() {
        let (d, cache, id) = unpacked();
        let moved = "b".repeat(64);
        std::fs::rename(d.path().join(&id), d.path().join(&moved)).expect("rename");
        let err = check_unpacked(&cache, &req("engine", "0-3", &moved)).expect_err("mismatch");
        assert!(err.to_string().contains("holds bundle"), "{err}");
    }
}
