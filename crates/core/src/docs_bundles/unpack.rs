//! Unpacking a bundle into the cache folder, with the verify limits: the stream is capped at the hard size and file
//! limits, every path is checked, every file's size and sha256 must match the manifest, and the folder is renamed
//! into place only when all of it checked out, so a half-unpacked bundle is never served.

use std::collections::BTreeMap;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use vyasa_common::AppError;

use super::manifest::Manifest;

/// The most bytes a bundle unpacks to (the builder's limit).
pub const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The most files a bundle holds, its manifest included (the builder's limit).
pub const MAX_FILES: usize = 200_000;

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
    std::fs::create_dir_all(cache).map_err(|e| io(cache, &e))?;
    let tmp = tempdir_in(cache)?;
    let result = unpack_into(archive, &tmp, expect);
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
    Ok(manifest)
}

/// A fresh `.unpack-<n>` folder in `cache` (hidden, so never a bundle id).
fn tempdir_in(cache: &Path) -> Result<PathBuf, AppError> {
    for _ in 0..16 {
        let dir = cache.join(format!(".unpack-{:016x}", rand::random::<u64>()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io(&dir, &e)),
        }
    }
    Err(AppError::internal_msg("docs bundle: no free unpack folder"))
}

/// What the stream held: path below the version folder -> (size, sha256).
type Seen = BTreeMap<String, (u64, String)>;

fn unpack_into(archive: impl Read, dir: &Path, expect: Option<&str>) -> Result<Manifest, AppError> {
    let decoder = zstd::Decoder::new(archive).map_err(|e| refused(format!("zstd: {e}")))?;
    let mut tar = tar::Archive::new(decoder);
    let entries = tar.entries().map_err(|e| refused(format!("tar: {e}")))?;
    let mut root: Option<String> = None;
    let mut seen = Seen::new();
    let mut total: u64 = 0;
    for entry in entries {
        let mut entry = entry.map_err(|e| refused(format!("tar: {e}")))?;
        if seen.len() >= MAX_FILES {
            return Err(refused(format!("more than {MAX_FILES} files")));
        }
        let kind = entry.header().entry_type();
        if !kind.is_file() {
            return Err(refused(format!("entry of type {kind:?}: only files")));
        }
        let raw = entry.path_bytes();
        let name = std::str::from_utf8(&raw)
            .map_err(|_| refused("a path that is not UTF-8"))?
            .to_owned();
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
        let declared = entry
            .header()
            .size()
            .map_err(|e| refused(format!("tar: {e}")))?;
        let left = MAX_BYTES - total;
        if declared > left {
            return Err(refused(format!("more than {MAX_BYTES} bytes")));
        }
        let (size, sha) = copy_checked(&mut entry, &dir.join(&rel), left)?;
        total += size;
        seen.insert(rel, (size, sha));
    }
    let root = root.ok_or_else(|| refused("an empty archive"))?;
    check(dir, &root, &seen, total, expect)
}

/// Writes `entry` to `to`, reading at most `limit` bytes; returns its size and sha256.
fn copy_checked(entry: &mut impl Read, to: &Path, limit: u64) -> Result<(u64, String), AppError> {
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
            return Err(refused(format!("more than {MAX_BYTES} bytes")));
        }
        hash.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(|e| io(to, &e))?;
    }
    out.flush().map_err(|e| io(to, &e))?;
    Ok((size, hex::encode(hash.finalize())))
}

/// The unpacked folder against its manifest: same root, exactly the listed files, each with its size and sha256.
fn check(
    dir: &Path,
    root: &str,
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
    if root != want_root {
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

    #[test]
    fn safe_segments_rules() {
        assert_eq!(safe_segments("a/b.html"), Some(vec!["a", "b.html"]));
        assert_eq!(safe_segments(""), None);
        assert_eq!(safe_segments("a/../b"), None);
        assert_eq!(safe_segments("a/\u{7}"), None);
        assert_eq!(safe_segments(&"a".repeat(1025)), None);
    }
}
