//! Point a channel at a bundle: `vyasa docs activate` (docs bundles stage 2a) and the API's activate route
//! (stage 2b).
//!
//! The CLI activates with [`ActivationGate::Force`]. With an archive ([`activate_archive`]) the bundle is unpacked
//! with every check of [`unpack`], stored at [`storage_path`] (where every other node's warm-up fetches it) and
//! activated. Without one ([`activate_unpacked`]) the folder already in this node's cache is checked file by file as
//! an unpack would ([`verify_unpacked`]: regular files only, the manifest's file set, sizes and sha256) and the
//! archive must already be in storage and pass every check of an unpack for this id ([`check_archive`]), so no
//! other node is left refusing the version this one serves. Either way its HTML is checked against the site's
//! sanitizer ([`super::verify::check_html`], as verify does), so a bundle that never passed it is not served
//! (design section 5, step 2); an `uploaded` bundle is moved to `verified`, and the bundle is recorded (state
//! `verified`) when the site does not hold it yet.
//!
//! The API activates with [`ActivationGate::Checked`]: the bundle must already be recorded and have passed the
//! check (`checked`, or `active` for a roll-forward); its archive was stored by the import and checked by verify.
//!
//! Either way the channel is created when it does not exist, and the bundle is activated, in one transaction
//! ([`DocsBundlesRepo::record_and_activate`]). The channel slug must be the bundle's `version_slug`: the pages link
//! to `/docs/<product>/<version_slug>/…`, so another slug would break every internal link.

use std::path::Path;
use std::sync::Arc;

use vyasa_common::AppError;
use vyasa_db::repo::{Activation, ActivationGate, ChannelSettings, DocsBundlesRepo, NewDocsBundle};

use super::cache::{Cache, Index};
use super::unpack::{check_archive, make_durable, unpack, verify_unpacked, MAX_BYTES};
use super::warm::storage_path;
use crate::media::storage::StorageBackend;

/// The site's docs sanitizer (`vyasa_themes::sanitize_docs_html`), run under [`ActivationGate::Force`] only.
pub type Sanitize = dyn Fn(&str) -> String + Send + Sync;

/// What to activate.
#[derive(Debug, Clone)]
pub struct ActivateRequest<'a> {
    /// The product (`engine`).
    pub product: &'a str,
    /// The channel slug; must equal the bundle's `version_slug`.
    pub slug: &'a str,
    /// The bundle.
    pub bundle_id: &'a str,
    /// The switcher label; for a new channel the bundle's suggested label (or its version) when not given.
    pub label: Option<&'a str>,
    /// The switcher position; 0 for a new channel when not given.
    pub position: Option<i32>,
    /// Mark the channel as the product's latest (the target of `/docs/<product>`).
    pub latest: bool,
}

/// Checks that `req.bundle_id` is unpacked in `cache`, that every file matches its manifest, and that it fits the
/// channel; returns its index.
///
/// # Errors
/// Not found when the bundle is not unpacked here; validation when a file does not match the manifest (a changed
/// page, a link, a missing or extra file) or the bundle is for another product or another version slug.
pub fn check_unpacked(cache: &Cache, req: &ActivateRequest<'_>) -> Result<Arc<Index>, AppError> {
    if !cache.is_unpacked(req.bundle_id) {
        return Err(AppError::not_found(
            "unpacked docs bundle",
            format!("{} in {}", req.bundle_id, cache.dir().display()),
        ));
    }
    // Serving trusts the folder; an activation checks every file, so a folder changed or extracted by hand after
    // an unpack is refused here.
    let m = verify_unpacked(&cache.dir().join(req.bundle_id), req.bundle_id)?;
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

/// The largest archive file `--archive` reads: twice the unpacked limit, far more than zstd adds to any input.
pub const MAX_ARCHIVE_BYTES: u64 = 2 * MAX_BYTES;

/// Unpacks the archive at `archive` (its id must be `req.bundle_id`), stores it where the warm-up of every node
/// fetches it (unless storage holds these bytes already), and activates it as [`activate_unpacked`] does.
///
/// # Errors
/// A refusal of the unpack (an archive over [`MAX_ARCHIVE_BYTES`] included), a storage or read error, and the
/// errors of [`activate_unpacked`].
pub async fn activate_archive(
    repo: &DocsBundlesRepo,
    cache: &Arc<Cache>,
    storage: &dyn StorageBackend,
    archive: &Path,
    req: &ActivateRequest<'_>,
    sanitize: &Sanitize,
) -> Result<Activation, AppError> {
    let read_error = |e: std::io::Error| {
        AppError::validation(format!("docs bundle archive {}: {e}", archive.display()))
    };
    let len = tokio::fs::metadata(archive)
        .await
        .map_err(read_error)?
        .len();
    if len > MAX_ARCHIVE_BYTES {
        return Err(AppError::validation(format!(
            "docs bundle archive {}: {len} bytes, over {MAX_ARCHIVE_BYTES}",
            archive.display()
        )));
    }
    let bytes = tokio::fs::read(archive).await.map_err(read_error)?;
    let dir = cache.dir().to_path_buf();
    let id = req.bundle_id.to_owned();
    let bytes = tokio::task::spawn_blocking(move || {
        // This process may exit as soon as the activation is recorded (`vyasa docs activate`): the folder is
        // made durable and marked before that, not left to the unpack's background thread.
        unpack(bytes.as_slice(), &dir, Some(&id))?;
        make_durable(&dir, &id).map(|()| bytes)
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("docs bundle unpack task: {e}")))??;
    let path = storage_path(req.bundle_id);
    // A rewrite truncates the object first: a node fetching meanwhile would read a short archive.
    let stored = match storage.get(&path).await {
        Ok(old) => old == bytes,
        Err(AppError::NotFound { .. }) => false,
        Err(e) => return Err(e),
    };
    if !stored {
        storage.put(&path, &bytes).await?;
    }
    activate(
        repo,
        cache,
        storage,
        req,
        Gate::Force(Stored::Checked, sanitize),
    )
    .await
}

/// How [`activate`] admits the bundle.
#[derive(Clone, Copy)]
enum Gate<'a> {
    /// [`ActivationGate::Force`] (the CLI): the archive in storage as [`Stored`] says, the HTML against the
    /// sanitizer.
    Force(Stored, &'a Sanitize),
    /// [`ActivationGate::Checked`] (the API): recorded, and passed the check.
    Checked,
}

/// What [`activate`] knows of the archive in storage.
#[derive(Clone, Copy)]
enum Stored {
    /// Stored (or found equal) by [`activate_archive`] from the bytes it unpacked.
    Checked,
    /// Not seen yet: fetched and checked before anything is recorded.
    Unknown,
}

/// Checks the bundle unpacked in `cache` ([`check_unpacked`]), then creates or updates the channel and activates the
/// bundle on it under `gate`, in one transaction.
///
/// Under [`ActivationGate::Force`] (the CLI) the archive in `storage` must pass every check of an unpack for this id
/// ([`check_archive`], nothing written) and every page must be a fixed point of `sanitize`; the bundle is then
/// recorded as `verified`, or moved there from `uploaded`. Under [`ActivationGate::Checked`] (the API) it must be
/// recorded and `checked` or `active`; `sanitize` is not run (it passed in verify, before the check).
///
/// # Errors
/// The errors of [`check_unpacked`]; under [`ActivationGate::Force`] not found when the archive is not in storage,
/// another storage error as it is, a refusal when the stored archive is not this bundle's (another bundle's, or
/// truncated), a validation error when a page is not a fixed point of `sanitize`; under
/// [`ActivationGate::Checked`] a validation error for a bundle the site does not hold or that did not pass the
/// check; the errors of [`DocsBundlesRepo::record_and_activate`] (a frozen channel is a conflict). Nothing is
/// written to the channels on an error.
pub async fn activate_unpacked(
    repo: &DocsBundlesRepo,
    cache: &Arc<Cache>,
    storage: &dyn StorageBackend,
    req: &ActivateRequest<'_>,
    gate: ActivationGate,
    sanitize: &Sanitize,
) -> Result<Activation, AppError> {
    let gate = match gate {
        ActivationGate::Force => Gate::Force(Stored::Unknown, sanitize),
        ActivationGate::Checked => Gate::Checked,
    };
    activate(repo, cache, storage, req, gate).await
}

async fn activate(
    repo: &DocsBundlesRepo,
    cache: &Arc<Cache>,
    storage: &dyn StorageBackend,
    req: &ActivateRequest<'_>,
    gate: Gate<'_>,
) -> Result<Activation, AppError> {
    let index = {
        let cache = Arc::clone(cache);
        let owned = OwnedRequest::from(req);
        tokio::task::spawn_blocking(move || check_unpacked(&cache, &owned.as_request()))
            .await
            .map_err(|e| AppError::internal_msg(format!("docs bundle check task: {e}")))??
    };
    // Every other node (and this one after a restart on an empty disk) unpacks the bundle from storage: what is
    // there must unpack as this bundle, or those nodes refuse the version this one serves.
    if let Gate::Checked = gate {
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
    if let Gate::Force(Stored::Unknown, _) = gate {
        let path = storage_path(req.bundle_id);
        let bytes = match storage.get(&path).await {
            Ok(b) => b,
            Err(AppError::NotFound { .. }) => {
                return Err(AppError::not_found(
                    "docs bundle archive in storage",
                    format!("{path}; activate with --archive <file.tar.zst> to store it"),
                ));
            }
            Err(e) => return Err(e),
        };
        let id = req.bundle_id.to_owned();
        tokio::task::spawn_blocking(move || check_archive(bytes.as_slice(), &id).map(|_| ()))
            .await
            .map_err(|e| AppError::internal_msg(format!("docs bundle check task: {e}")))?
            .map_err(|e| {
                AppError::validation(format!(
                    "the archive in storage at {path} is not this bundle's: {e}; activate with --archive \
                     <file.tar.zst> to store it again"
                ))
            })?;
    }
    if let Gate::Force(_, sanitize) = gate {
        // Whatever put the files in the cache (warm, an operator, a verify that stopped between the unpack and its
        // HTML check), nothing is served that the sanitizer would change.
        super::verify::check_html(&cache.dir().join(req.bundle_id), sanitize)?;
        // An import whose verify did not finish left it `uploaded`; its HTML has now passed, which is what
        // `verified` means. Compare-and-set: any other state is left as it is for the repo to judge.
        repo.set_state(req.bundle_id, "uploaded", "verified")
            .await?;
    }
    let m = &index.manifest;
    let count = |n: u64, what: &str| {
        i64::try_from(n)
            .map_err(|_| AppError::validation(format!("bundle {what} {n} is too large")))
    };
    let new_label = if m.label.is_empty() {
        &m.version
    } else {
        &m.label
    };
    repo.record_and_activate(
        &NewDocsBundle {
            bundle_id: req.bundle_id,
            product: &m.product,
            version: &m.version,
            source_commit: &m.source.commit,
            page_count: count(m.page_count, "page count")?,
            bytes: count(m.total_bytes, "size")?,
            state: "verified",
        },
        req.slug,
        &ChannelSettings {
            label: req.label,
            new_label,
            position: req.position,
            latest: req.latest,
        },
        match gate {
            Gate::Force(..) => ActivationGate::Force,
            Gate::Checked => ActivationGate::Checked,
        },
    )
    .await
}

/// An [`ActivateRequest`] that a blocking task can own.
struct OwnedRequest {
    product: String,
    slug: String,
    bundle_id: String,
}

impl From<&ActivateRequest<'_>> for OwnedRequest {
    fn from(r: &ActivateRequest<'_>) -> Self {
        Self {
            product: r.product.to_owned(),
            slug: r.slug.to_owned(),
            bundle_id: r.bundle_id.to_owned(),
        }
    }
}

impl OwnedRequest {
    fn as_request(&self) -> ActivateRequest<'_> {
        ActivateRequest {
            product: &self.product,
            slug: &self.slug,
            bundle_id: &self.bundle_id,
            label: None,
            position: None,
            latest: false,
        }
    }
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
        // Marked durable, so only the content check can refuse it.
        std::fs::write(d.path().join(format!("{moved}.unpacked")), b"").expect("marker");
        let err = check_unpacked(&cache, &req("engine", "0-3", &moved)).expect_err("mismatch");
        assert!(err.to_string().contains("was expected"), "{err}");
    }

    #[test]
    fn a_page_changed_after_the_unpack_is_refused() {
        let (_d, cache, id) = unpacked();
        let page = cache.dir().join(&id).join("pages/_root.html");
        std::fs::write(&page, "<p>ROOT</p>").expect("write");
        let err = check_unpacked(&cache, &req("engine", "0-3", &id)).expect_err("changed");
        assert!(
            err.to_string().contains("pages/_root.html does not match"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_the_folder_is_refused() {
        let (d, cache, id) = unpacked();
        let page = cache.dir().join(&id).join("pages/_root.html");
        let target = d.path().join("outside.html");
        std::fs::write(&target, "<p>root</p>").expect("write");
        std::fs::remove_file(&page).expect("rm");
        std::os::unix::fs::symlink(&target, &page).expect("symlink");
        let err = check_unpacked(&cache, &req("engine", "0-3", &id)).expect_err("link");
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }

    #[test]
    fn a_file_the_manifest_does_not_list_is_refused() {
        let (_d, cache, id) = unpacked();
        std::fs::write(cache.dir().join(&id).join("pages/extra.html"), "x").expect("write");
        let err = check_unpacked(&cache, &req("engine", "0-3", &id)).expect_err("extra");
        assert!(err.to_string().contains("files in the archive"), "{err}");
    }
}
