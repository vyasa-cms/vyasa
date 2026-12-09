//! Unpacking a bundle into the cache folder, with the verify limits: the stream is capped at the hard size and file
//! limits, every path is checked, every file's size and sha256 must match the manifest, and the folder is renamed
//! into place only when all of it checked out, so a half-unpacked bundle is never served.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use vyasa_common::AppError;

use super::manifest::Manifest;

/// The most bytes a bundle unpacks to (the builder's limit).
pub const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The most files a bundle holds, its manifest included (the builder's limit).
pub const MAX_FILES: usize = 200_000;
/// The largest `manifest.json` (a 200,000-file manifest is about 40 MiB). Every later read of it checks this first.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;
/// The longest GNU long-name (`L`) entry: a 1,024-byte path and its NUL.
const MAX_LONG_NAME: u64 = 1025;
/// The tar framing allowed per file on top of its bytes: its header, a long-name header and name, and padding.
const FRAMING_PER_FILE: u64 = 4096;
/// The tar framing allowed once per archive: the end blocks and the record padding.
const FRAMING_SLACK: u64 = 64 * 1024;

/// The hard limits an unpack holds a bundle to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// The most bytes of file content, the manifest's included.
    pub bytes: u64,
    /// The most files, the manifest included.
    pub files: usize,
    /// The largest `manifest.json`.
    pub manifest: u64,
}

impl Limits {
    /// The builder's limits.
    pub const BUNDLE: Self = Self {
        bytes: MAX_BYTES,
        files: MAX_FILES,
        manifest: MAX_MANIFEST_BYTES,
    };

    /// The most bytes the decompressed tar stream may hold.
    fn stream(self) -> u64 {
        let files = u64::try_from(self.files).unwrap_or(u64::MAX);
        self.bytes
            .saturating_add(files.saturating_mul(FRAMING_PER_FILE))
            .saturating_add(FRAMING_SLACK)
    }
}

/// A reader that fails once more than `left` bytes were read through it, so nothing `tar` reads is unbounded.
struct Capped<R> {
    inner: R,
    left: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        let n64 = n as u64;
        if n64 > self.left {
            return Err(std::io::Error::other(
                "the tar stream is longer than the limits allow",
            ));
        }
        self.left -= n64;
        Ok(n)
    }
}

fn refused(message: impl std::fmt::Display) -> AppError {
    AppError::validation(format!("docs bundle refused: {message}"))
}

fn io(what: &Path, e: &std::io::Error) -> AppError {
    AppError::internal_msg(format!("docs bundle: {}: {e}", what.display()))
}

/// `path` split into checked segments: relative, `/`-separated, no empty, `.`, `..`, backslash, NUL or control
/// character, and no segment starting with `.` (no hidden files, no `..` in any spelling).
pub(crate) fn safe_segments(path: &str) -> Option<Vec<&str>> {
    if path.is_empty() || path.len() > 1024 {
        return None;
    }
    let segs: Vec<&str> = path.split('/').collect();
    let ok = segs.iter().all(|s| {
        !s.is_empty()
            && !s.starts_with('.')
            && s.len() <= 255
            && !s.chars().any(|c| c == '\\' || c.is_control())
    });
    ok.then_some(segs)
}

/// Unpacks the `tar.zst` read from `archive` into `cache/<bundle_id>/` and returns its manifest. When `expect` is
/// given the bundle must have that id. An already-unpacked bundle is left as it is.
///
/// # Errors
/// A validation error for a bundle that breaks a limit or does not match its manifest (the caller marks it
/// `refused`); an internal error when the cache folder cannot be written.
pub fn unpack(
    archive: impl Read,
    cache: &Path,
    expect: Option<&str>,
) -> Result<Manifest, AppError> {
    unpack_with(archive, cache, expect, Limits::BUNDLE)
}

/// [`unpack`] with the given limits.
pub(crate) fn unpack_with(
    archive: impl Read,
    cache: &Path,
    expect: Option<&str>,
    limits: Limits,
) -> Result<Manifest, AppError> {
    std::fs::create_dir_all(cache).map_err(|e| io(cache, &e))?;
    let tmp = tempdir_in(cache)?;
    let result = unpack_into(archive, &tmp, expect, limits).and_then(|m| {
        // Every file and the folder are synced before the rename, so after a crash the renamed folder never names a
        // file whose data is not on disk. Once, at the end, and only for a bundle that checked out.
        sync_unpacked(&tmp, &m)?;
        Ok(m)
    });
    let manifest = match result {
        Ok(m) => m,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
    };
    let dest = cache.join(&manifest.bundle_id);
    if dest.is_dir() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Ok(manifest);
    }
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_dir_all(&tmp);
        // Another unpack of the same bundle won the race: its folder is as good as ours.
        if dest.is_dir() {
            return Ok(manifest);
        }
        return Err(io(&dest, &e));
    }
    sync_dir(cache)?;
    Ok(manifest)
}

/// Makes the unpacked folder `dir` (every file of `m`, its manifest and its folders) durable before the rename.
///
/// On Linux one `syncfs` of the cache's filesystem writes it all back in a single pass: a sync per file costs a
/// journal commit each (14.6 s for 30,000 pages on a CI runner, 1.7 s with no sync at all), `syncfs` about the
/// write-back time. Elsewhere each file and folder is synced, [`SYNC_THREADS`] at a time.
fn sync_unpacked(dir: &Path, m: &Manifest) -> Result<(), AppError> {
    #[cfg(target_os = "linux")]
    {
        let _ = m;
        let f = std::fs::File::open(dir).map_err(|e| io(dir, &e))?;
        rustix::fs::syncfs(&f).map_err(|e| io(dir, &std::io::Error::from(e)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        sync_files(dir, m)?;
        sync_dir(dir)
    }
}

/// How many threads sync an unpacked bundle's files.
#[cfg(not(target_os = "linux"))]
const SYNC_THREADS: usize = 16;

/// Syncs the data of every file of `m` (and its manifest) below `dir`, [`SYNC_THREADS`] at a time.
#[cfg(not(target_os = "linux"))]
fn sync_files(dir: &Path, m: &Manifest) -> Result<(), AppError> {
    let mut paths: Vec<PathBuf> = m.files.iter().map(|f| dir.join(&f.path)).collect();
    paths.push(dir.join("manifest.json"));
    let chunk = paths.len().div_ceil(SYNC_THREADS).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = paths
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    for path in part {
                        std::fs::File::open(path)
                            .and_then(|f| f.sync_data())
                            .map_err(|e| io(path, &e))?;
                    }
                    Ok::<(), AppError>(())
                })
            })
            .collect();
        for w in workers {
            w.join()
                .map_err(|_| AppError::internal_msg("docs bundle: a sync thread panicked"))??;
        }
        Ok::<(), AppError>(())
    })?;
    // The entries of the subfolders (`pages/guides/…`); `dir` itself is synced by the caller.
    let folders: std::collections::BTreeSet<&Path> = paths
        .iter()
        .filter_map(|p| p.parent())
        .filter(|p| *p != dir)
        .collect();
    for folder in folders {
        sync_dir(folder)?;
    }
    Ok(())
}

/// Syncs the folder `dir` itself (its entries), where the platform allows opening a folder.
fn sync_dir(dir: &Path) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        let f = std::fs::File::open(dir).map_err(|e| io(dir, &e))?;
        f.sync_all().map_err(|e| io(dir, &e))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The prefix of the folders an unpack writes into; [`sweep_stale`] removes old ones.
const UNPACK_PREFIX: &str = ".unpack-";

/// A fresh `.unpack-<n>` folder in `cache` (hidden, so never a bundle id).
fn tempdir_in(cache: &Path) -> Result<PathBuf, AppError> {
    for _ in 0..16 {
        let dir = cache.join(format!("{UNPACK_PREFIX}{:016x}", rand::random::<u64>()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io(&dir, &e)),
        }
    }
    Err(AppError::internal_msg("docs bundle: no free unpack folder"))
}

/// Removes the `.unpack-*` folders in `cache` last changed more than `older_than` ago: what an unpack killed
/// half-way left. Younger ones may belong to a running unpack of another process on the same folder and stay.
/// Returns how many were removed; a folder that cannot be read or removed is skipped.
#[must_use]
pub fn sweep_stale(cache: &Path, older_than: std::time::Duration) -> usize {
    sweep_prefixed(cache, UNPACK_PREFIX, older_than)
}

/// Removes the folders in `dir` whose name starts with `prefix` and that were last changed more than `older_than`
/// ago (the leftovers of a killed unpack or index build); returns how many it removed.
#[must_use]
pub fn sweep_prefixed(dir: &Path, prefix: &str, older_than: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > older_than));
        if old && std::fs::remove_dir_all(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// What the stream held: path below the version folder -> (size, sha256).
type Seen = BTreeMap<String, (u64, String)>;

/// The paths written so far, lowercased, so that two that would collide (`a` and `a/b`, or `A` and `a` on a
/// case-insensitive disk) are a refusal rather than a write error.
#[derive(Default)]
struct Taken {
    files: HashSet<String>,
    folders: HashSet<String>,
}

impl Taken {
    fn take(&mut self, rel: &str) -> Result<(), AppError> {
        let lower = rel.to_lowercase();
        let mut folders = Vec::new();
        let mut at = 0;
        while let Some(i) = lower[at..].find('/') {
            folders.push(&lower[..at + i]);
            at += i + 1;
        }
        if self.files.contains(&lower)
            || self.folders.contains(&lower)
            || folders.iter().any(|f| self.files.contains(*f))
        {
            return Err(refused(format!("{rel} collides with another path")));
        }
        for f in folders {
            self.folders.insert(f.to_owned());
        }
        self.files.insert(lower);
        Ok(())
    }
}

fn tar_error(e: &std::io::Error) -> AppError {
    refused(format!("tar: {e}"))
}

fn unpack_into(
    archive: impl Read,
    dir: &Path,
    expect: Option<&str>,
    limits: Limits,
) -> Result<Manifest, AppError> {
    let decoder = zstd::Decoder::new(archive).map_err(|e| refused(format!("zstd: {e}")))?;
    let mut tar = tar::Archive::new(Capped {
        inner: decoder,
        left: limits.stream(),
    });
    // Raw: `tar` itself would read long-name and pax entries into memory without a cap.
    let entries = tar.entries().map_err(|e| tar_error(&e))?.raw(true);
    let mut root: Option<String> = None;
    let mut seen = Seen::new();
    let mut taken = Taken::default();
    let mut long_name: Option<Vec<u8>> = None;
    let mut total: u64 = 0;
    for entry in entries {
        let mut entry = entry.map_err(|e| tar_error(&e))?;
        let kind = entry.header().entry_type();
        let declared = entry.header().size().map_err(|e| tar_error(&e))?;
        if kind.is_gnu_longname() {
            if long_name.is_some() {
                return Err(refused("two long names for one entry"));
            }
            long_name = Some(read_long_name(&mut entry, declared)?);
            continue;
        }
        if !kind.is_file() {
            return Err(refused(format!("entry of type {kind:?}: only files")));
        }
        if seen.len() >= limits.files {
            return Err(refused(format!("more than {} files", limits.files)));
        }
        let raw = long_name
            .take()
            .unwrap_or_else(|| entry.path_bytes().into_owned());
        let name = String::from_utf8(raw).map_err(|_| refused("a path that is not UTF-8"))?;
        let segs = safe_segments(&name).ok_or_else(|| refused(format!("unsafe path {name:?}")))?;
        let [product, slug, rest @ ..] = segs.as_slice() else {
            return Err(refused(format!(
                "{name:?} is not below <product>/<version>/"
            )));
        };
        if rest.is_empty() {
            return Err(refused(format!(
                "{name:?} is not below <product>/<version>/"
            )));
        }
        let this_root = format!("{product}/{slug}");
        match &root {
            None => root = Some(this_root),
            Some(r) if *r == this_root => {}
            Some(r) => return Err(refused(format!("two roots: {r} and {this_root}"))),
        }
        let rel = rest.join("/");
        if seen.contains_key(&rel) {
            return Err(refused(format!("{rel} twice")));
        }
        taken.take(&rel)?;
        let left = limits.bytes - total;
        let limit = if rel == "manifest.json" {
            left.min(limits.manifest)
        } else {
            left
        };
        let over = || {
            if limit < left {
                refused(format!("manifest.json over {} bytes", limits.manifest))
            } else {
                refused(format!("more than {} bytes", limits.bytes))
            }
        };
        if declared > limit {
            return Err(over());
        }
        let (size, sha) = copy_checked(&mut entry, &dir.join(&rel), limit)?.ok_or_else(over)?;
        total += size;
        seen.insert(rel, (size, sha));
    }
    if long_name.is_some() {
        return Err(refused("a long name with no entry after it"));
    }
    let root = root.ok_or_else(|| refused("an empty archive"))?;
    check(dir, Some(&root), &seen, total, expect)
}

/// The path of a GNU long-name entry: at most [`MAX_LONG_NAME`] bytes, read with a cap, its trailing NULs dropped.
fn read_long_name(entry: &mut impl Read, declared: u64) -> Result<Vec<u8>, AppError> {
    if declared > MAX_LONG_NAME {
        return Err(refused(format!("a long name of {declared} bytes")));
    }
    let mut name = Vec::new();
    entry
        .take(MAX_LONG_NAME + 1)
        .read_to_end(&mut name)
        .map_err(|e| tar_error(&e))?;
    if name.len() as u64 > MAX_LONG_NAME {
        return Err(refused("a long name over its declared size"));
    }
    while name.last() == Some(&0) {
        name.pop();
    }
    Ok(name)
}

/// Writes `entry` to `to`, reading at most `limit` bytes, and syncs it; returns its size and sha256, or `None` when
/// the entry holds more than `limit`.
fn copy_checked(
    entry: &mut impl Read,
    to: &Path,
    limit: u64,
) -> Result<Option<(u64, String)>, AppError> {
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io(parent, &e))?;
    }
    let mut out = std::fs::File::create_new(to).map_err(|e| io(to, &e))?;
    let mut hash = Sha256::new();
    let mut size: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    let mut limited = entry.take(limit.saturating_add(1));
    loop {
        let n = limited
            .read(&mut buf)
            .map_err(|e| refused(format!("read: {e}")))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > limit {
            return Ok(None);
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|e| io(to, &e))?;
    }
    Ok(Some((size, hex::encode(hash.finalize()))))
}

/// Checks a bundle folder already in the cache as an unpack would: only folders and regular files (no link, no
/// device), safe names within the limits, exactly the files the manifest lists with their sizes and sha256, and
/// the manifest's id equal to `expect`. Used before an activation trusts a folder it did not unpack itself.
///
/// # Errors
/// A validation error (`docs bundle refused: …`) naming the first thing that does not match; an internal error
/// when the folder cannot be read.
pub fn verify_unpacked(dir: &Path, expect: &str) -> Result<Manifest, AppError> {
    verify_unpacked_with(dir, expect, Limits::BUNDLE)
}

fn verify_unpacked_with(dir: &Path, expect: &str, limits: Limits) -> Result<Manifest, AppError> {
    let mut seen = Seen::new();
    let mut total: u64 = 0;
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = stack.pop() {
        let entries = std::fs::read_dir(&folder).map_err(|e| io(&folder, &e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io(&folder, &e))?;
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| refused("a path that is not UTF-8"))?;
            let rel = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if safe_segments(&rel).is_none() {
                return Err(refused(format!("unsafe path {rel:?}")));
            }
            // The entry itself, never what a link points at.
            let kind = entry.file_type().map_err(|e| io(&entry.path(), &e))?;
            if kind.is_dir() {
                stack.push((entry.path(), rel));
                continue;
            }
            if !kind.is_file() {
                return Err(refused(format!("{rel} is not a regular file")));
            }
            if seen.len() >= limits.files {
                return Err(refused(format!("more than {} files", limits.files)));
            }
            let left = limits.bytes - total;
            let limit = if rel == "manifest.json" {
                left.min(limits.manifest)
            } else {
                left
            };
            let (size, sha) = hash_file(&entry.path(), limit)?
                .ok_or_else(|| refused(format!("{rel}: over the size limits")))?;
            total += size;
            seen.insert(rel, (size, sha));
        }
    }
    if !seen.contains_key("manifest.json") {
        return Err(refused("no manifest.json"));
    }
    check(dir, None, &seen, total, Some(expect))
}

/// The size and sha256 of the file at `path`, or none when it holds more than `limit` bytes.
fn hash_file(path: &Path, limit: u64) -> Result<Option<(u64, String)>, AppError> {
    let file = std::fs::File::open(path).map_err(|e| io(path, &e))?;
    let mut limited = file.take(limit.saturating_add(1));
    let mut hash = Sha256::new();
    let mut size: u64 = 0;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = limited.read(&mut buf).map_err(|e| io(path, &e))?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > limit {
            return Ok(None);
        }
        hash.update(&buf[..n]);
    }
    Ok(Some((size, hex::encode(hash.finalize()))))
}

/// Reads `manifest.json` in `dir`, refusing one over [`MAX_MANIFEST_BYTES`] before reading it.
///
/// # Errors
/// An internal error naming the file when it is missing, too large or unreadable.
pub(crate) fn read_manifest_file(dir: &Path) -> Result<Vec<u8>, AppError> {
    let path = dir.join("manifest.json");
    let len = std::fs::metadata(&path).map_err(|e| io(&path, &e))?.len();
    if len > MAX_MANIFEST_BYTES {
        return Err(AppError::internal_msg(format!(
            "docs bundle: {}: {len} bytes, over {MAX_MANIFEST_BYTES}",
            path.display()
        )));
    }
    std::fs::read(&path).map_err(|e| io(&path, &e))
}

/// The unpacked folder against its manifest: same root, exactly the listed files, each with its size and sha256.
fn check(
    dir: &Path,
    root: Option<&str>,
    seen: &Seen,
    total: u64,
    expect: Option<&str>,
) -> Result<Manifest, AppError> {
    let path = dir.join("manifest.json");
    let bytes = std::fs::read(&path).map_err(|_| refused("no manifest.json"))?;
    let m = Manifest::parse(&bytes)?;
    if let Some(id) = expect {
        if m.bundle_id != id {
            return Err(refused(format!(
                "bundle_id {} where {id} was expected",
                m.bundle_id
            )));
        }
    }
    let want_root = format!("{}/{}", m.product, m.version_slug);
    if let Some(root) = root.filter(|r| *r != want_root) {
        return Err(refused(format!(
            "archive root {root}, manifest says {want_root}"
        )));
    }
    let mut listed = BTreeMap::new();
    for f in &m.files {
        if f.path == "manifest.json" || listed.insert(f.path.as_str(), f).is_some() {
            return Err(refused(format!("manifest lists {} twice", f.path)));
        }
    }
    for page in &m.pages {
        let stem = if page.path.is_empty() {
            "_root"
        } else {
            page.path.as_str()
        };
        for ext in ["html", "json"] {
            let file = format!("pages/{stem}.{ext}");
            if !listed.contains_key(file.as_str()) {
                return Err(refused(format!("page {:?} has no {file}", page.path)));
            }
        }
    }
    let files = seen.len() - 1;
    if files != listed.len() {
        return Err(refused(format!(
            "{files} files in the archive, {} in the manifest",
            listed.len()
        )));
    }
    let manifest_size = seen.get("manifest.json").map_or(0, |(s, _)| *s);
    for (rel, (size, sha)) in seen {
        if rel == "manifest.json" {
            continue;
        }
        let Some(f) = listed.get(rel.as_str()) else {
            return Err(refused(format!("{rel} is not in the manifest")));
        };
        if f.size != *size || f.sha256 != *sha {
            return Err(refused(format!("{rel} does not match the manifest")));
        }
    }
    if m.total_bytes != total - manifest_size {
        return Err(refused(format!(
            "total_bytes {} but the files hold {}",
            m.total_bytes,
            total - manifest_size
        )));
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_bundles::test_bundle::{bundle, manifest_for, pack};

    const FILES: &[(&str, &str)] = &[
        ("pages/_root.html", "<p>root</p>"),
        ("pages/_root.json", "{}"),
        ("pages/guides/install.html", "<p>install</p>"),
        ("pages/guides/install.json", "{}"),
        ("redirects.json", "{}"),
    ];

    fn refusal(bytes: &[u8]) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = unpack(bytes, dir.path(), None).expect_err("refused");
        // Nothing is left behind: no bundle folder, no unpack folder.
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 0);
        err.to_string()
    }

    #[test]
    fn unpacks_a_bundle_into_its_id_folder() {
        let (id, bytes) = bundle("0-3", FILES);
        let dir = tempfile::tempdir().expect("tempdir");
        let m = unpack(bytes.as_slice(), dir.path(), Some(&id)).expect("unpacks");
        assert_eq!(m.bundle_id, id);
        let html = std::fs::read_to_string(dir.path().join(&id).join("pages/guides/install.html"))
            .expect("page");
        assert_eq!(html, "<p>install</p>");
        // Again: the folder is there, nothing changes and no unpack folder is left.
        unpack(bytes.as_slice(), dir.path(), None).expect("again");
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 1);
    }

    #[test]
    fn refuses_another_id_than_expected() {
        let (_, bytes) = bundle("0-3", FILES);
        let dir = tempfile::tempdir().expect("tempdir");
        let err =
            unpack(bytes.as_slice(), dir.path(), Some(&"0".repeat(64))).expect_err("other id");
        assert!(err.to_string().contains("expected"), "{err}");
    }

    #[test]
    fn refuses_a_file_that_does_not_match() {
        let manifest = manifest_for("0-3", FILES);
        let mut entries: Vec<(String, Vec<u8>)> = FILES
            .iter()
            .map(|(p, t)| (format!("engine/0-3/{p}"), t.as_bytes().to_vec()))
            .collect();
        entries[2].1 = b"<p>changed</p>".to_vec();
        entries.push(("engine/0-3/manifest.json".into(), manifest.clone()));
        assert!(refusal(&pack(&entries)).contains("does not match"));
        // A file the manifest does not list.
        let mut extra = entries.clone();
        extra[2].1 = b"<p>install</p>".to_vec();
        extra.push(("engine/0-3/pages/extra.html".into(), b"x".to_vec()));
        assert!(refusal(&pack(&extra)).contains("files in the archive"));
        // A listed file missing.
        let mut missing = extra.clone();
        missing.retain(|(p, _)| !p.ends_with("extra.html") && !p.ends_with("redirects.json"));
        assert!(refusal(&pack(&missing)).contains("files in the archive"));
        // No manifest at all.
        let none: Vec<_> = entries
            .into_iter()
            .filter(|(p, _)| !p.ends_with("manifest.json"))
            .collect();
        assert!(refusal(&pack(&none)).contains("no manifest"));
    }

    #[test]
    fn refuses_a_root_other_than_the_manifests() {
        let manifest = manifest_for("0-3", &[]);
        let entries = vec![("engine/0-2/manifest.json".to_owned(), manifest)];
        assert!(refusal(&pack(&entries)).contains("archive root"));
        let two = vec![
            ("engine/0-3/a.html".to_owned(), b"a".to_vec()),
            ("engine/0-2/b.html".to_owned(), b"b".to_vec()),
        ];
        assert!(refusal(&pack(&two)).contains("two roots"));
        let shallow = vec![("engine/a.html".to_owned(), b"a".to_vec())];
        assert!(refusal(&pack(&shallow)).contains("below"));
        assert!(refusal(&pack(&[])).contains("empty"));
        assert!(refusal(b"not zstd").contains("zstd") || refusal(b"not zstd").contains("tar"));
    }

    /// A tar entry with a raw name the `tar` builder would refuse to write.
    fn raw_entry(name: &str, kind: tar::EntryType) -> Vec<u8> {
        let mut h = tar::Header::new_old();
        h.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        h.set_entry_type(kind);
        h.set_size(1);
        h.set_mode(0o644);
        h.set_cksum();
        let mut tar = Vec::new();
        tar.extend_from_slice(h.as_bytes());
        let mut block = vec![0u8; 512];
        block[0] = b'x';
        tar.extend_from_slice(&block);
        tar.extend_from_slice(&[0u8; 1024]);
        zstd::encode_all(tar.as_slice(), 3).expect("zstd")
    }

    #[test]
    fn refuses_unsafe_paths_and_non_files() {
        for name in [
            "engine/0-3/../x",
            "/engine/0-3/x",
            "engine/0-3//x",
            "engine/0-3/.hidden",
            "engine/0-3/a\\b",
        ] {
            let err = refusal(&raw_entry(name, tar::EntryType::Regular));
            assert!(err.contains("unsafe path"), "{name}: {err}");
        }
        let err = refusal(&raw_entry("engine/0-3/link", tar::EntryType::Symlink));
        assert!(err.contains("only files"), "{err}");
        let err = refusal(&raw_entry("engine/0-3/d", tar::EntryType::Directory));
        assert!(err.contains("only files"), "{err}");
    }

    #[test]
    fn refuses_a_duplicate_entry() {
        let entries = vec![
            ("engine/0-3/a.html".to_owned(), b"a".to_vec()),
            ("engine/0-3/a.html".to_owned(), b"a".to_vec()),
        ];
        assert!(refusal(&pack(&entries)).contains("twice"));
    }

    /// A GNU long-name header declaring `size` bytes, followed by that many bytes of name and the end blocks.
    fn long_name_entry(size: usize) -> Vec<u8> {
        let mut h = tar::Header::new_gnu();
        h.as_gnu_mut().expect("gnu").name[..13].copy_from_slice(b"././@LongLink");
        h.set_entry_type(tar::EntryType::GNULongName);
        h.set_size(size as u64);
        h.set_mode(0o644);
        h.set_cksum();
        let mut tar = h.as_bytes().to_vec();
        tar.resize(512 + size.div_ceil(512) * 512, b'a');
        tar.extend_from_slice(&[0u8; 1024]);
        zstd::encode_all(tar.as_slice(), 3).expect("zstd")
    }

    #[test]
    fn long_names_are_capped_and_pax_headers_refused() {
        let err = refusal(&long_name_entry(2000));
        assert!(err.contains("a long name of 2000 bytes"), "{err}");
        let err = refusal(&raw_entry("engine/0-3/x", tar::EntryType::XHeader));
        assert!(err.contains("only files"), "{err}");
        let err = refusal(&raw_entry("engine/0-3/x", tar::EntryType::XGlobalHeader));
        assert!(err.contains("only files"), "{err}");
        // A path over 100 bytes goes through a long-name entry and unpacks.
        let long = format!("pages/{}.html", "n".repeat(150));
        let long_json = long.replace(".html", ".json");
        let mut files = FILES.to_vec();
        files.push((&long, "<p>long</p>"));
        files.push((&long_json, "{}"));
        let (id, bytes) = bundle("0-3", &files);
        let dir = tempfile::tempdir().expect("tempdir");
        unpack(bytes.as_slice(), dir.path(), Some(&id)).expect("unpacks");
        assert!(dir.path().join(&id).join(&long).is_file());
    }

    #[test]
    fn the_stream_is_capped() {
        let mut capped = Capped {
            inner: [7u8; 10].as_slice(),
            left: 5,
        };
        let mut out = Vec::new();
        assert!(capped.read_to_end(&mut out).is_err());
        let mut fits = Capped {
            inner: [7u8; 10].as_slice(),
            left: 10,
        };
        assert_eq!(fits.read_to_end(&mut out).expect("fits"), 10);
        let small = Limits {
            bytes: 10,
            files: 2,
            manifest: 5,
        };
        assert_eq!(small.stream(), 10 + 2 * FRAMING_PER_FILE + FRAMING_SLACK);
    }

    fn total_and_manifest(files: &[(&str, &str)]) -> (u64, u64) {
        let manifest = manifest_for("0-3", files).len() as u64;
        let content: usize = files.iter().map(|(_, t)| t.len()).sum();
        (content as u64 + manifest, manifest)
    }

    fn refusal_with(bytes: &[u8], limits: Limits) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = unpack_with(bytes, dir.path(), None, limits).expect_err("refused");
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 0);
        err.to_string()
    }

    #[test]
    fn the_limits_hold() {
        let (_, bytes) = bundle("0-3", FILES);
        let (total, manifest) = total_and_manifest(FILES);
        let files = FILES.len() + 1;
        let exact = Limits {
            bytes: total,
            files,
            manifest,
        };
        let dir = tempfile::tempdir().expect("tempdir");
        unpack_with(bytes.as_slice(), dir.path(), None, exact).expect("at the limits");
        let err = refusal_with(
            &bytes,
            Limits {
                bytes: total - 1,
                ..exact
            },
        );
        assert!(
            err.contains(&format!("more than {} bytes", total - 1)),
            "{err}"
        );
        let err = refusal_with(
            &bytes,
            Limits {
                files: files - 1,
                ..exact
            },
        );
        assert!(
            err.contains(&format!("more than {} files", files - 1)),
            "{err}"
        );
        let err = refusal_with(
            &bytes,
            Limits {
                manifest: manifest - 1,
                ..exact
            },
        );
        assert!(err.contains("manifest.json over"), "{err}");
        // One file larger than all that is left: refused from its header, before any byte of it is read.
        let big = "x".repeat(4096);
        let one = [
            ("pages/_root.html", big.as_str()),
            ("pages/_root.json", "{}"),
        ];
        let (_, bytes) = bundle("0-3", &one);
        let err = refusal_with(
            &bytes,
            Limits {
                bytes: 100,
                ..exact
            },
        );
        assert!(err.contains("more than 100 bytes"), "{err}");
    }

    #[test]
    fn refuses_paths_that_collide() {
        for (a, b) in [
            ("a", "a/b"),
            ("a/b", "a"),
            ("A.html", "a.html"),
            ("D/x", "d"),
        ] {
            let entries = vec![
                (format!("engine/0-3/{a}"), b"1".to_vec()),
                (format!("engine/0-3/{b}"), b"2".to_vec()),
            ];
            let err = refusal(&pack(&entries));
            assert!(err.contains("collides"), "{a} vs {b}: {err}");
        }
    }

    #[test]
    fn refuses_a_page_without_its_files() {
        let files = [
            ("pages/_root.html", "<p>root</p>"),
            ("pages/_root.json", "{}"),
            ("pages/x.html", "<p>x</p>"),
        ];
        let (_, bytes) = bundle("0-3", &files);
        let err = refusal(&bytes);
        assert!(err.contains("has no pages/x.json"), "{err}");
    }

    #[test]
    fn sweep_removes_only_old_unpack_folders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        for name in [".unpack-old", ".unpack-new", "bundle"] {
            std::fs::create_dir(dir.path().join(name)).expect("mkdir");
            std::fs::write(dir.path().join(name).join("f"), b"x").expect("write");
        }
        for name in [".unpack-old", "bundle"] {
            std::fs::File::open(dir.path().join(name))
                .and_then(|f| f.set_modified(hour_ago))
                .expect("mtime");
        }
        let one_hour = std::time::Duration::from_secs(3600);
        assert_eq!(sweep_stale(dir.path(), one_hour), 1);
        assert!(!dir.path().join(".unpack-old").exists());
        assert!(dir.path().join(".unpack-new").is_dir());
        assert!(dir.path().join("bundle").is_dir());
        assert_eq!(sweep_stale(&dir.path().join("missing"), one_hour), 0);
    }

    #[test]
    fn safe_segments_rules() {
        assert_eq!(safe_segments("a/b.html"), Some(vec!["a", "b.html"]));
        assert_eq!(safe_segments(""), None);
        assert_eq!(safe_segments("a/../b"), None);
        assert_eq!(safe_segments("a/\u{7}"), None);
        assert_eq!(safe_segments(&"a".repeat(1025)), None);
    }
}
