//! Importing a bundle (docs bundles stage 2b, step 1): the archive fetched from a release URL is checked against the
//! sha256 the caller expects, its manifest is read from the archive, the archive is stored under
//! [`super::warm::storage_path`] and the bundle is recorded as `uploaded`. Nothing is unpacked or served here: the
//! verify job checks every file, and only a `checked` bundle may be activated.
//!
//! Live sites pull from the release host with the expected hash, so CI holds no credential for a live site; a URL
//! that is not below one of the configured release prefixes is refused before anything is fetched.

use std::io::Read;

use sha2::{Digest, Sha256};
use vyasa_common::AppError;
use vyasa_db::repo::{DocsBundleRow, DocsBundlesRepo, NewDocsBundle};

use super::manifest::Manifest;
use super::unpack::{
    read_long_name, safe_segments, tar_error, Capped, Limits, MAX_BYTES, MAX_FILES,
};
use super::warm::storage_path;
use crate::media::storage::StorageBackend;

/// The most bytes an archive may have as fetched (compressed).
pub const MAX_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;
/// The most bytes a manifest may have.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

fn refused(message: impl std::fmt::Display) -> AppError {
    AppError::validation(format!("docs bundle import refused: {message}"))
}

/// Checks that `url` is below one of `prefixes` (checked when the configuration loads) and that the part below it is a plain path (letters, digits and
/// `.-_+/`, no empty, `.` or `..` segment, no query, fragment or escape), so the fetch cannot be steered elsewhere.
///
/// # Errors
/// A validation error when no prefix is configured, the URL is below none of them, or its path is not plain.
pub fn check_url<'a>(url: &'a str, prefixes: &[String]) -> Result<&'a str, AppError> {
    if prefixes.is_empty() {
        return Err(refused(
            "no release host is configured (VYASA_DOCS_RELEASE_PREFIXES)",
        ));
    }
    let Some(rest) = prefixes.iter().find_map(|p| url.strip_prefix(p.as_str())) else {
        return Err(refused(format!(
            "{url:?} is not below a configured release prefix ({})",
            prefixes.join(", ")
        )));
    };
    let plain = rest
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+' | '/'));
    if !plain || safe_segments(rest).is_none() || rest.split('/').any(|s| s == "..") {
        return Err(refused(format!(
            "{url:?} is not a plain release asset path"
        )));
    }
    Ok(url)
}

/// `hex` as a lower-case sha256.
///
/// # Errors
/// A validation error unless it is 64 hex digits.
pub fn parse_sha256(hex: &str) -> Result<String, AppError> {
    let hex = hex.trim();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(hex.to_ascii_lowercase())
    } else {
        Err(refused(format!("{hex:?} is not a sha256 (64 hex digits)")))
    }
}

/// The manifest of the archive: the `<product>/<slug>/manifest.json` entry, parsed and its id checked. The other
/// entries are skipped (the verify job checks them), within the unpack's file and size limits.
///
/// # Errors
/// A validation error when the archive is not a `tar.zst`, breaks a limit, has no manifest, or its manifest does not
/// parse or does not match its folder.
pub fn read_manifest(archive: impl Read) -> Result<Manifest, AppError> {
    let decoder = zstd::Decoder::new(archive).map_err(|e| refused(format!("zstd: {e}")))?;
    // As the unpack reads: the decompressed stream is capped, and raw entries keep `tar` from reading a long-name or
    // pax payload into memory without a cap before any check below runs.
    let mut tar = tar::Archive::new(Capped::new(decoder, Limits::BUNDLE.stream()));
    let entries = tar.entries().map_err(|e| tar_error(&e))?.raw(true);
    let mut total: u64 = 0;
    let mut files: usize = 0;
    let mut long_name: Option<Vec<u8>> = None;
    for entry in entries {
        let mut entry = entry.map_err(|e| tar_error(&e))?;
        let kind = entry.header().entry_type();
        let size = entry.header().size().map_err(|e| tar_error(&e))?;
        if kind.is_gnu_longname() {
            if long_name.is_some() {
                return Err(refused("two long names for one entry"));
            }
            long_name = Some(read_long_name(&mut entry, size)?);
            continue;
        }
        if !kind.is_file() {
            return Err(refused(format!("entry of type {kind:?}: only files")));
        }
        if files >= MAX_FILES {
            return Err(refused(format!("more than {MAX_FILES} files")));
        }
        files += 1;
        total = total.saturating_add(size);
        if total > MAX_BYTES {
            return Err(refused(format!("more than {MAX_BYTES} bytes unpacked")));
        }
        let raw = long_name
            .take()
            .unwrap_or_else(|| entry.path_bytes().into_owned());
        let name = std::str::from_utf8(&raw).map_err(|_| refused("a path that is not UTF-8"))?;
        let segs = safe_segments(name);
        let Some([product, slug, "manifest.json"]) = segs.as_deref() else {
            continue;
        };
        let (product, slug) = ((*product).to_owned(), (*slug).to_owned());
        if size > MAX_MANIFEST_BYTES {
            return Err(refused(format!("manifest.json of {size} bytes")));
        }
        let mut bytes = Vec::new();
        entry
            .take(MAX_MANIFEST_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|e| refused(format!("tar: {e}")))?;
        let m = Manifest::parse(&bytes)?;
        if m.product != product || m.version_slug != slug {
            return Err(refused(format!(
                "the manifest in {product}/{slug}/ is for {}/{}",
                m.product, m.version_slug
            )));
        }
        return Ok(m);
    }
    Err(refused("no <product>/<version>/manifest.json"))
}

/// What an import did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imported {
    /// The bundle as recorded (an already-recorded bundle keeps its row and state).
    pub bundle: DocsBundleRow,
    /// The version's address segment (`0-3`), the channel slug it can serve.
    pub version_slug: String,
    /// False when the bundle was already recorded: nothing was stored or changed.
    pub new: bool,
}

/// Imports `archive`, fetched by the caller, whose sha256 must be `sha256`: reads its manifest, stores it and records
/// it as `uploaded`. Importing a bundle the site already holds changes nothing.
///
/// # Errors
/// A validation error for a hash mismatch, an archive over [`MAX_ARCHIVE_BYTES`], or a manifest
/// [`read_manifest`] refuses; the storage or database error otherwise.
pub async fn import(
    archive: Vec<u8>,
    sha256: &str,
    storage: &dyn StorageBackend,
    repo: &DocsBundlesRepo,
) -> Result<Imported, AppError> {
    let want = parse_sha256(sha256)?;
    if archive.len() > MAX_ARCHIVE_BYTES {
        return Err(refused(format!(
            "an archive of {} bytes (the most is {MAX_ARCHIVE_BYTES})",
            archive.len()
        )));
    }
    let (archive, got, manifest) = tokio::task::spawn_blocking(move || {
        let got = hex::encode(Sha256::digest(&archive));
        let manifest = if got == want {
            Some(read_manifest(archive.as_slice()))
        } else {
            None
        };
        (archive, got, manifest)
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("docs bundle import task: {e}")))?;
    let Some(manifest) = manifest else {
        return Err(refused(format!(
            "the archive's sha256 is {got}, not the expected {}",
            sha256.trim().to_ascii_lowercase()
        )));
    };
    let m = manifest?;
    // Under the bundle's import lock until the row is written: a second importer of the same id waits, then finds
    // the row and leaves the stored archive alone.
    let mut lock = repo.lock_import(&m.bundle_id).await?;
    if lock.is_recorded(&m.bundle_id).await? {
        drop(lock);
        let bundle = repo.bundle(&m.bundle_id).await?.ok_or_else(|| {
            AppError::internal_msg("docs bundle import: the recorded row is gone")
        })?;
        return Ok(Imported {
            bundle,
            version_slug: m.version_slug,
            new: false,
        });
    }
    let count = |n: u64, what: &str| {
        i64::try_from(n).map_err(|_| refused(format!("bundle {what} {n} is too large")))
    };
    // Stored before it is recorded: a recorded bundle always has its archive.
    storage.put(&storage_path(&m.bundle_id), &archive).await?;
    lock.insert(&NewDocsBundle {
        bundle_id: &m.bundle_id,
        product: &m.product,
        version: &m.version,
        source_commit: &m.source.commit,
        page_count: count(m.page_count, "page count")?,
        bytes: count(m.total_bytes, "size")?,
        state: "uploaded",
    })
    .await?;
    let bundle = repo.bundle(&m.bundle_id).await?.ok_or_else(|| {
        AppError::internal_msg("docs bundle import: the row just written is gone")
    })?;
    Ok(Imported {
        bundle,
        version_slug: m.version_slug,
        new: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_bundles::test_bundle::{bundle, manifest_for, pack};
    use crate::media::storage::LocalFsBackend;

    const PREFIX: &str = "https://github.com/example-org/product/releases/download/";

    fn prefixes() -> Vec<String> {
        vec![PREFIX.to_owned()]
    }

    #[test]
    fn urls_must_be_plain_paths_below_a_prefix() {
        let ok = format!("{PREFIX}v0.3.0/engine-0-3.docs.tar.zst");
        assert_eq!(check_url(&ok, &prefixes()).expect("ok"), ok);
        assert!(check_url(&ok, &[]).is_err(), "no prefix configured");
        for bad in [
            "https://github.com/example-org/other/releases/download/v1/x.tar.zst".to_owned(),
            "https://github.com.evil.example/example-org/product/releases/download/v1/x".to_owned(),
            format!("{PREFIX}../../../evil/x.tar.zst"),
            format!("{PREFIX}v1/%2e%2e/x"),
            format!("{PREFIX}v1/x?y=1"),
            format!("{PREFIX}v1/x#f"),
            format!("{PREFIX}v1//x"),
            format!("{PREFIX}v1/.x"),
            PREFIX.to_owned(),
        ] {
            assert!(check_url(&bad, &prefixes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn sha256_is_64_hex_digits_lowered() {
        let up = "A".repeat(64);
        assert_eq!(
            parse_sha256(&format!(" {up}\n")).expect("ok"),
            "a".repeat(64)
        );
        assert!(parse_sha256(&"a".repeat(63)).is_err());
        assert!(parse_sha256(&"g".repeat(64)).is_err());
    }

    #[test]
    fn reads_the_manifest_wherever_it_is() {
        let (id, bytes) = bundle("0-3", &[("pages/_root.html", "r"), ("pages/a.html", "a")]);
        assert_eq!(read_manifest(bytes.as_slice()).expect("read").bundle_id, id);
        // Manifest first, as the builder packs it.
        let m = manifest_for("0-3", &[("pages/_root.html", "r")]);
        let first = pack(&[
            ("engine/0-3/manifest.json".into(), m),
            ("engine/0-3/pages/_root.html".into(), b"r".to_vec()),
        ]);
        assert_eq!(
            read_manifest(first.as_slice()).expect("read").version_slug,
            "0-3"
        );
    }

    #[test]
    fn refuses_archives_without_a_fitting_manifest() {
        let none = pack(&[("engine/0-3/pages/_root.html".into(), b"r".to_vec())]);
        assert!(read_manifest(none.as_slice()).is_err());
        let m = manifest_for("0-3", &[]);
        let moved = pack(&[("engine/0-4/manifest.json".into(), m)]);
        let err = read_manifest(moved.as_slice()).expect_err("wrong folder");
        assert!(err.to_string().contains("is for engine/0-3"), "{err}");
        let mut v: serde_json::Value =
            serde_json::from_slice(&manifest_for("0-3", &[])).expect("json");
        v["page_count"] = serde_json::json!(7);
        let forged = pack(&[(
            "engine/0-3/manifest.json".into(),
            serde_json::to_vec(&v).expect("json"),
        )]);
        assert!(
            read_manifest(forged.as_slice()).is_err(),
            "id no longer matches"
        );
        assert!(read_manifest(&b"not zstd"[..]).is_err());
    }

    #[tokio::test]
    async fn imports_once_and_refuses_a_wrong_hash() {
        let db = vyasa_testkit::TestDb::new().await;
        let repo = DocsBundlesRepo::new(db.pool().clone());
        let store = tempfile::tempdir().expect("tempdir");
        let storage = LocalFsBackend::new(store.path());
        let (id, bytes) = bundle("0-3", &[("pages/_root.html", "r")]);
        let sha = hex::encode(Sha256::digest(&bytes));

        let err = import(bytes.clone(), &"0".repeat(64), &storage, &repo)
            .await
            .expect_err("wrong hash");
        assert!(err.to_string().contains(&sha), "{err}");
        assert!(repo.bundle(&id).await.expect("db").is_none());
        assert!(
            storage.get(&storage_path(&id)).await.is_err(),
            "nothing stored"
        );

        let first = import(bytes.clone(), &sha.to_ascii_uppercase(), &storage, &repo)
            .await
            .expect("import");
        assert!(first.new);
        assert_eq!(first.version_slug, "0-3");
        assert_eq!(first.bundle.bundle_id, id);
        assert_eq!(first.bundle.state, "uploaded");
        assert_eq!(first.bundle.page_count, 1);
        assert_eq!(
            storage.get(&storage_path(&id)).await.expect("stored"),
            bytes
        );

        let again = import(bytes, &sha, &storage, &repo).await.expect("again");
        assert!(!again.new);
        assert_eq!(again.bundle, first.bundle);
    }
}
