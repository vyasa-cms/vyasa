//! Unpacking a bundle into the cache folder, with the verify limits: the stream is capped at the hard size and file
//! limits, every path is checked, every file's size and sha256 must match the manifest, and the folder is renamed
//! into place only when all of it checked out, so a half-unpacked bundle is never served. It is made durable after
//! the rename (a marker beside it, a boot record until then): see [`unpack_at`].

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
    pub(crate) fn stream(self) -> u64 {
        let files = u64::try_from(self.files).unwrap_or(u64::MAX);
        self.bytes
            .saturating_add(files.saturating_mul(FRAMING_PER_FILE))
            .saturating_add(FRAMING_SLACK)
    }
}

/// A reader that fails once more than `left` bytes were read through it, so nothing `tar` reads is unbounded.
pub(crate) struct Capped<R> {
    inner: R,
    left: u64,
}

impl<R> Capped<R> {
    /// `inner`, failing past `left` bytes.
    pub(crate) fn new(inner: R, left: u64) -> Self {
        Self { inner, left }
    }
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
    unpack_at(archive, cache, expect, limits, boot_id())
}

/// [`unpack_with`] as if this boot's id were `boot`.
///
/// Serving does not wait for the files to reach the disk (that alone is about 9 s for 480 MiB on a CI runner, the
/// whole budget of an unpack). With a boot id the folder is renamed into place once checked, beside a boot record
/// `<id>.boot`; a background thread then makes it durable and writes the marker `<id>.unpacked`. Within one boot
/// the page cache holds every written byte, so the folder is whole; only a power loss or an OS crash can lose
/// unsynced data, and that changes the boot id, so after it [`is_proven`] refuses an unmarked folder and
/// [`sweep_unproven`] removes it. Without a boot id the files are synced before the rename and the marker written
/// at once.
fn unpack_at(
    archive: impl Read,
    cache: &Path,
    expect: Option<&str>,
    limits: Limits,
    boot: Option<&str>,
) -> Result<Manifest, AppError> {
    std::fs::create_dir_all(cache).map_err(|e| io(cache, &e))?;
    let tmp = tempdir_in(cache)?;
    let result = unpack_into(archive, Some(&tmp), expect, limits).and_then(|m| {
        if boot.is_none() {
            sync_files(&tmp, &m)?;
            sync_dir(&tmp)?;
        }
        Ok(m)
    });
    let manifest = match result {
        Ok(m) => m,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
    };
    let id = manifest.bundle_id.clone();
    let dest = cache.join(&id);
    if dest.is_dir() {
        if is_proven(cache, &id, boot) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Ok(manifest);
        }
        // Left by another boot and never marked: its files may be short. Ours replace it.
        if let Err(e) = std::fs::remove_dir_all(&dest) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(io(&dest, &e));
        }
    }
    // A marker left without its folder (a folder removed by hand) must not vouch for this one.
    if let Err(e) = remove_if_present(&marker_path(cache, &id)) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if let Some(boot) = boot {
        let record = boot_record_path(cache, &id);
        if let Err(e) = std::fs::write(&record, boot) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(io(&record, &e));
        }
    }
    if let Err(e) = std::fs::rename(&tmp, &dest) {
        let _ = std::fs::remove_dir_all(&tmp);
        // Another unpack of the same bundle won the race: its folder is as good as ours.
        if dest.is_dir() {
            return Ok(manifest);
        }
        return Err(io(&dest, &e));
    }
    if boot.is_some() {
        make_durable_in_background(cache.to_path_buf(), id);
    } else {
        sync_dir(cache)?;
        mark_durable(cache, &id)?;
    }
    Ok(manifest)
}

/// The file whose presence says `cache/<id>` reached the disk whole.
fn marker_path(cache: &Path, id: &str) -> PathBuf {
    cache.join(format!("{id}.unpacked"))
}

/// The file naming the boot in which `cache/<id>` was renamed into place (until its marker is written).
fn boot_record_path(cache: &Path, id: &str) -> PathBuf {
    cache.join(format!("{id}.boot"))
}

fn remove_if_present(path: &Path) -> Result<(), AppError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io(path, &e)),
    }
}

/// This boot's id (`/proc/sys/kernel/random/boot_id`), read once; none where there is no such file.
#[must_use]
pub fn boot_id() -> Option<&'static str> {
    static BOOT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    })
    .as_deref()
}

/// Whether the folder `cache/<id>` can be trusted to be whole: its marker is there, or it was renamed into place
/// in this boot (`boot`), so what was written is still in the page cache.
#[must_use]
pub fn is_proven(cache: &Path, id: &str, boot: Option<&str>) -> bool {
    if marker_path(cache, id).is_file() {
        return true;
    }
    let this_boot = boot.is_some_and(|b| {
        std::fs::read_to_string(boot_record_path(cache, id)).is_ok_and(|r| r.trim() == b)
    });
    // `make_durable` writes the marker and then removes the record, and may do both between the two reads above.
    this_boot || marker_path(cache, id).is_file()
}

/// Syncs `cache/<id>` and writes its marker, on a thread of its own; a failure is logged and leaves the folder
/// unmarked (served for the rest of this boot, removed by the boot sweep after a crash).
fn make_durable_in_background(cache: PathBuf, id: String) {
    let spawned = std::thread::Builder::new()
        .name("docs-bundle-sync".into())
        .spawn(move || {
            if let Err(e) = make_durable(&cache, &id) {
                tracing::warn!(bundle = %id, error = %e, "docs bundle: the unpacked folder is not marked durable");
            }
        });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "docs bundle: no thread to sync an unpacked folder");
    }
}

/// Whether `id` is a bundle id (64 lower-case hex digits): the only names an unpack gives a folder in the cache.
#[must_use]
pub fn is_bundle_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Writes `cache/<id>` back to the disk, then its marker; the boot record is removed last. [`unpack`] does this on
/// a thread of its own; a process that exits right after an unpack (the activation command) calls it to wait.
///
/// # Errors
/// An internal error when the folder cannot be synced or the marker written.
pub fn make_durable(cache: &Path, id: &str) -> Result<(), AppError> {
    let dir = cache.join(id);
    sync_tree(&dir)?;
    mark_durable(cache, id)?;
    remove_if_present(&boot_record_path(cache, id))
}

/// Writes and syncs the marker of `cache/<id>`, then the cache folder's entries.
fn mark_durable(cache: &Path, id: &str) -> Result<(), AppError> {
    let marker = marker_path(cache, id);
    let f = std::fs::File::create(&marker).map_err(|e| io(&marker, &e))?;
    f.sync_all().map_err(|e| io(&marker, &e))?;
    sync_dir(cache)
}

/// Makes the folder `dir` durable: on Linux one `syncfs` of its filesystem (one write-back pass; a sync per file
/// costs a journal commit each), elsewhere every file and folder below it.
fn sync_tree(dir: &Path) -> Result<(), AppError> {
    #[cfg(target_os = "linux")]
    {
        let f = std::fs::File::open(dir).map_err(|e| io(dir, &e))?;
        rustix::fs::syncfs(&f).map_err(|e| io(dir, &std::io::Error::from(e)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let m = Manifest::parse(&read_manifest_file(dir)?)?;
        sync_files(dir, &m)?;
        sync_dir(dir)
    }
}

/// Removes every bundle folder in `cache` that [`is_proven`] does not vouch for under `boot` (unpacked in another
/// boot and never marked: after a crash its files may be short), with its boot record, and the markers and boot
/// records whose folder is gone. A folder unpacked in this boot and not marked yet is synced and marked now,
/// before it returns. Only names an unpack makes are touched: a folder named by a bundle id ([`is_bundle_id`]) and
/// `<id>.unpacked` / `<id>.boot` of one; anything else in the folder is left alone. Returns how many folders it
/// removed; anything it cannot read or remove is skipped.
#[must_use]
pub fn sweep_unproven(cache: &Path, boot: Option<&str>) -> usize {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir {
            if !is_bundle_id(name) || marker_path(cache, name).is_file() {
                continue;
            }
            if is_proven(cache, name, boot) {
                if let Err(e) = make_durable(cache, name) {
                    tracing::warn!(bundle = %name, error = %e, "docs bundle: the unpacked folder is not marked durable");
                }
                continue;
            }
            if std::fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
                let _ = std::fs::remove_file(boot_record_path(cache, name));
            }
        } else if let Some(id) = name
            .strip_suffix(".unpacked")
            .or_else(|| name.strip_suffix(".boot"))
        {
            if is_bundle_id(id) && !cache.join(id).is_dir() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    removed
}

/// How many threads sync an unpacked bundle's files.
const SYNC_THREADS: usize = 16;

/// Syncs the data of every file of `m` (and its manifest) below `dir`, [`SYNC_THREADS`] at a time, then the
/// entries of its subfolders. Where there is no boot id (and on every platform but Linux, for the marker).
#[cfg(unix)]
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
                        // Opened for writing: some platforms refuse a sync of a read-only handle.
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(path)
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

/// No file sync where the platform is not Unix (no such target is built).
#[cfg(not(unix))]
fn sync_files(_dir: &Path, _m: &Manifest) -> Result<(), AppError> {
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
        // Case only: two Unicode spellings of one name (composed and decomposed) still collide on macOS, a
        // development machine's case; the write then fails as an internal error instead of a refusal.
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

pub(crate) fn tar_error(e: &std::io::Error) -> AppError {
    refused(format!("tar: {e}"))
}

/// Runs every check of [`unpack`] over the `tar.zst` read from `archive` without writing a file: the stream within
/// the limits, safe paths, every file's size and sha256 against the manifest, and the manifest's id equal to
/// `expect`. For an archive already in storage that an activation is about to vouch for.
///
/// # Errors
/// The validation errors of [`unpack`].
pub fn check_archive(archive: impl Read, expect: &str) -> Result<Manifest, AppError> {
    unpack_into(archive, None, Some(expect), Limits::BUNDLE)
}

/// Reads the archive, writing its files below `dir` when one is given, and checks it as [`unpack`] describes.
fn unpack_into(
    archive: impl Read,
    dir: Option<&Path>,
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
    let mut manifest_bytes: Option<Vec<u8>> = None;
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
        let to = dir.map(|d| d.join(&rel));
        let keep = (rel == "manifest.json").then(Vec::new);
        let (size, sha, kept) =
            copy_checked(&mut entry, to.as_deref(), limit, keep)?.ok_or_else(over)?;
        if kept.is_some() {
            manifest_bytes = kept;
        }
        total += size;
        seen.insert(rel, (size, sha));
    }
    if long_name.is_some() {
        return Err(refused("a long name with no entry after it"));
    }
    let root = root.ok_or_else(|| refused("an empty archive"))?;
    let manifest_bytes = manifest_bytes.ok_or_else(|| refused("no manifest.json"))?;
    check(&manifest_bytes, Some(&root), &seen, total, expect)
}

/// The path of a GNU long-name entry: at most [`MAX_LONG_NAME`] bytes, read with a cap, its trailing NULs dropped.
pub(crate) fn read_long_name(entry: &mut impl Read, declared: u64) -> Result<Vec<u8>, AppError> {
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

/// The size and sha256 of a copied entry, and its bytes when they were kept.
type Copied = (u64, String, Option<Vec<u8>>);

/// Reads `entry`, at most `limit` bytes, writing it to `to` when given and into `keep` when given; returns its size,
/// sha256 and the kept bytes, or `None` when the entry holds more than `limit`.
fn copy_checked(
    entry: &mut impl Read,
    to: Option<&Path>,
    limit: u64,
    mut keep: Option<Vec<u8>>,
) -> Result<Option<Copied>, AppError> {
    let mut out = match to {
        Some(to) => {
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).map_err(|e| io(parent, &e))?;
            }
            Some((std::fs::File::create_new(to).map_err(|e| io(to, &e))?, to))
        }
        None => None,
    };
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
        if let Some((file, to)) = out.as_mut() {
            file.write_all(&buf[..n]).map_err(|e| io(to, &e))?;
        }
        if let Some(k) = keep.as_mut() {
            k.extend_from_slice(&buf[..n]);
        }
    }
    Ok(Some((size, hex::encode(hash.finalize()), keep)))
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
    let manifest_bytes = read_manifest_file(dir).map_err(|_| refused("no manifest.json"))?;
    check(&manifest_bytes, None, &seen, total, Some(expect))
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

/// The files seen against `manifest` (the bytes of `manifest.json`): same root, exactly the listed files, each with
/// its size and sha256.
fn check(
    manifest: &[u8],
    root: Option<&str>,
    seen: &Seen,
    total: u64,
    expect: Option<&str>,
) -> Result<Manifest, AppError> {
    let m = Manifest::parse(manifest)?;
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
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !names.iter().any(|n| n.starts_with(UNPACK_PREFIX)),
            "{names:?}"
        );
        assert_eq!(
            names.iter().filter(|n| dir.path().join(n).is_dir()).count(),
            1,
            "{names:?}"
        );
    }

    /// Waits up to 30 s for the background sync to mark `cache/<id>` and remove
    /// its boot record.
    fn wait_for_marker(cache: &Path, id: &str) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !marker_path(cache, id).is_file() || boot_record_path(cache, id).exists() {
            assert!(
                std::time::Instant::now() < until,
                "timed out waiting for marker and boot-record removal for {id}"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_folder_is_served_at_once_and_marked_durable_after_the_rename() {
        let (id, bytes) = bundle("0-3", FILES);
        let dir = tempfile::tempdir().expect("tempdir");
        unpack_at(
            bytes.as_slice(),
            dir.path(),
            Some(&id),
            Limits::BUNDLE,
            Some("boot-a"),
        )
        .expect("unpacks");
        // Trusted in this boot at once, through its boot record or its marker.
        assert!(is_proven(dir.path(), &id, Some("boot-a")));
        wait_for_marker(dir.path(), &id);
        // The marker vouches for it in any boot; the boot record is gone.
        assert!(is_proven(dir.path(), &id, Some("boot-b")));
        assert!(is_proven(dir.path(), &id, None));
    }

    #[test]
    fn without_a_boot_id_the_marker_is_written_before_unpack_returns() {
        let (id, bytes) = bundle("0-3", FILES);
        let dir = tempfile::tempdir().expect("tempdir");
        unpack_at(
            bytes.as_slice(),
            dir.path(),
            Some(&id),
            Limits::BUNDLE,
            None,
        )
        .expect("unpacks");
        assert!(marker_path(dir.path(), &id).is_file());
        assert!(!boot_record_path(dir.path(), &id).exists());
    }

    #[test]
    fn a_folder_stays_proven_while_its_marker_replaces_the_boot_record() {
        let cache = tempfile::tempdir().expect("tempdir");
        let id = "a".repeat(64);
        let (marker, record) = (
            marker_path(cache.path(), &id),
            boot_record_path(cache.path(), &id),
        );
        for round in 0..5_000 {
            let _ = std::fs::remove_file(&marker);
            std::fs::write(&record, "boot-a").expect("record");
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                // The end of `make_durable`: the marker first, then the record goes.
                s.spawn(|| {
                    start.wait();
                    std::fs::write(&marker, "").expect("marker");
                    std::fs::remove_file(&record).expect("record removed");
                });
                start.wait();
                for _ in 0..8 {
                    assert!(
                        is_proven(cache.path(), &id, Some("boot-a")),
                        "round {round}"
                    );
                }
            });
        }
    }

    #[test]
    fn an_unproven_folder_of_another_boot_is_replaced() {
        let (id, bytes) = bundle("0-3", FILES);
        let dir = tempfile::tempdir().expect("tempdir");
        // What a crash can leave: the folder renamed, a page short, no marker, the boot record of that boot.
        std::fs::create_dir_all(dir.path().join(&id).join("pages/guides")).expect("mkdir");
        std::fs::write(dir.path().join(&id).join("pages/guides/install.html"), b"").expect("page");
        std::fs::write(boot_record_path(dir.path(), &id), "boot-a").expect("record");
        assert!(!is_proven(dir.path(), &id, Some("boot-b")));
        unpack_at(
            bytes.as_slice(),
            dir.path(),
            Some(&id),
            Limits::BUNDLE,
            Some("boot-b"),
        )
        .expect("unpacks");
        let html = std::fs::read_to_string(dir.path().join(&id).join("pages/guides/install.html"))
            .expect("page");
        assert_eq!(html, "<p>install</p>");
        wait_for_marker(dir.path(), &id);
        assert!(!boot_record_path(dir.path(), &id).exists());
    }

    /// A bundle-id folder name (64 hex digits) from a short label.
    fn id_of(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    #[test]
    fn the_boot_sweep_removes_unproven_folders() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path();
        let (marked, other_boot, this_boot, no_record, gone) =
            (id_of(1), id_of(2), id_of(3), id_of(4), id_of(5));
        for name in [&marked, &other_boot, &this_boot, &no_record] {
            std::fs::create_dir(cache.join(name)).expect("mkdir");
        }
        std::fs::create_dir(cache.join(".unpack-x")).expect("mkdir");
        std::fs::write(marker_path(cache, &marked), b"").expect("marker");
        std::fs::write(boot_record_path(cache, &other_boot), "boot-a").expect("record");
        std::fs::write(boot_record_path(cache, &this_boot), "boot-b").expect("record");
        std::fs::write(marker_path(cache, &gone), b"").expect("orphan marker");
        std::fs::write(boot_record_path(cache, &gone), "boot-b").expect("orphan record");

        assert_eq!(sweep_unproven(cache, Some("boot-b")), 2);
        assert!(cache.join(&marked).is_dir());
        assert!(cache.join(&this_boot).is_dir());
        // Synced and marked before the sweep returns (Linux: one syncfs; elsewhere it needs a manifest).
        #[cfg(target_os = "linux")]
        {
            assert!(marker_path(cache, &this_boot).is_file());
            assert!(!boot_record_path(cache, &this_boot).exists());
        }
        assert!(!cache.join(&other_boot).exists());
        assert!(!boot_record_path(cache, &other_boot).exists());
        assert!(!cache.join(&no_record).exists());
        // Not a bundle folder: the stale-unpack sweep's.
        assert!(cache.join(".unpack-x").is_dir());
        // A marker or record whose folder is gone could vouch for a later folder of that id.
        assert!(!marker_path(cache, &gone).exists());
        assert!(!boot_record_path(cache, &gone).exists());
        assert_eq!(sweep_unproven(&cache.join("missing"), Some("boot-b")), 0);
    }

    #[test]
    fn the_boot_sweep_leaves_what_an_unpack_did_not_make() {
        for boot in [Some("boot-b"), None] {
            let dir = tempfile::tempdir().expect("tempdir");
            let cache = dir.path();
            std::fs::create_dir(cache.join("media")).expect("mkdir");
            std::fs::create_dir(cache.join(id_of(0xab).to_uppercase())).expect("mkdir");
            std::fs::write(cache.join("notes.boot"), "boot-a").expect("file");
            std::fs::write(cache.join("x.unpacked"), b"").expect("file");
            assert_eq!(sweep_unproven(cache, boot), 0);
            assert!(cache.join("media").is_dir());
            assert!(cache.join(id_of(0xab).to_uppercase()).is_dir());
            assert!(cache.join("notes.boot").is_file());
            assert!(cache.join("x.unpacked").is_file());
        }
    }

    #[test]
    fn without_a_boot_id_only_marked_folders_survive_the_sweep() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = dir.path();
        let (marked, recorded) = (id_of(1), id_of(2));
        for name in [&marked, &recorded] {
            std::fs::create_dir(cache.join(name)).expect("mkdir");
        }
        std::fs::write(marker_path(cache, &marked), b"").expect("marker");
        std::fs::write(boot_record_path(cache, &recorded), "boot-b").expect("record");
        assert_eq!(sweep_unproven(cache, None), 1);
        assert!(cache.join(&marked).is_dir());
        assert!(!cache.join(&recorded).exists());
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
    /// The `Capped` reader and the stream arithmetic only: with raw entries and the per-file limits no input reaches
    /// the stream cap before another limit refuses it, so it is a second line, not tested through `unpack_into`.
    fn the_capped_reader_and_the_stream_limit() {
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
    fn verify_holds_the_count_and_size_limits() {
        let (id, bytes) = bundle("0-3", FILES);
        let dir = tempfile::tempdir().expect("tempdir");
        unpack(bytes.as_slice(), dir.path(), Some(&id)).expect("unpacks");
        let folder = dir.path().join(&id);
        let (total, manifest) = total_and_manifest(FILES);
        let files = FILES.len() + 1;
        let exact = Limits {
            bytes: total,
            files,
            manifest,
        };
        verify_unpacked_with(&folder, &id, exact).expect("at the limits");
        let err = verify_unpacked_with(
            &folder,
            &id,
            Limits {
                files: files - 1,
                ..exact
            },
        )
        .expect_err("files")
        .to_string();
        assert!(
            err.contains(&format!("more than {} files", files - 1)),
            "{err}"
        );
        let err = verify_unpacked_with(
            &folder,
            &id,
            Limits {
                bytes: total - 1,
                ..exact
            },
        )
        .expect_err("bytes")
        .to_string();
        assert!(err.contains("over the size limits"), "{err}");
        let err = verify_unpacked_with(
            &folder,
            &id,
            Limits {
                manifest: manifest - 1,
                ..exact
            },
        )
        .expect_err("manifest")
        .to_string();
        assert!(err.contains("manifest.json: over the size limits"), "{err}");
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
