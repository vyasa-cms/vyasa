//! Packing a built version: the file list the manifest carries (sha256 and size of every file), the `bundle_id`
//! (the sha256 of the manifest written with an empty id), and one deterministic `tar.zst` (entries sorted by path,
//! mode 0644, mtime 0, uid/gid 0, no user or group names), so the same source gives the same bytes.

use std::io::Write as _;
use std::path::Path;

use sha2::{Digest, Sha256};

/// A file of the version folder.
pub struct File {
    /// Its path below the version folder, `/`-separated (`pages/guides/install.html`).
    pub path: String,
    /// Its bytes.
    pub bytes: Vec<u8>,
}

/// Every file below `dir`, sorted by path. `manifest.json` itself is left out.
///
/// # Errors
/// A folder or file that cannot be read, or a name that is not UTF-8.
pub fn files(dir: &Path) -> Result<Vec<File>, String> {
    let mut out = Vec::new();
    walk(dir, "", &mut out)?;
    out.retain(|f| f.path != "manifest.json");
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk(dir: &Path, prefix: &str, out: &mut Vec<File>) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", dir.display());
    for item in std::fs::read_dir(dir).map_err(err)? {
        let item = item.map_err(err)?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|n| format!("{}: not UTF-8: {}", dir.display(), n.to_string_lossy()))?;
        let path = format!("{prefix}{name}");
        let kind = item.file_type().map_err(err)?;
        if kind.is_dir() {
            walk(&item.path(), &format!("{path}/"), out)?;
        } else {
            let bytes = std::fs::read(item.path()).map_err(err)?;
            out.push(File { path, bytes });
        }
    }
    Ok(())
}

/// Lower-case hex sha256 of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> String {
    crate::hex(&Sha256::digest(bytes))
}

/// Writes `root/<path>` for each file, then `root/manifest.json`, as one tar compressed with zstd, to `to`.
///
/// # Errors
/// A file that cannot be written or a path tar cannot hold.
pub fn pack(root: &str, files: &[File], manifest: &[u8], to: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", to.display());
    let mut all: Vec<(String, &[u8])> = files
        .iter()
        .map(|f| (format!("{root}/{}", f.path), f.bytes.as_slice()))
        .collect();
    all.push((format!("{root}/manifest.json"), manifest));
    all.sort_by(|a, b| a.0.cmp(&b.0));
    // The tar streams through the encoder into the file: the version is in memory once (`files`), not three times.
    let out = std::fs::File::create(to).map_err(err)?;
    let mut z = zstd::Encoder::new(std::io::BufWriter::new(out), 19).map_err(err)?;
    z.include_checksum(true).map_err(err)?;
    let mut tar = tar::Builder::new(z);
    for (path, bytes) in all {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(0);
        h.set_uid(0);
        h.set_gid(0);
        tar.append_data(&mut h, &path, bytes).map_err(err)?;
    }
    let z = tar.into_inner().map_err(err)?;
    z.finish().map_err(err)?.flush().map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(dir: &Path, to: &Path) -> Vec<u8> {
        let files = files(dir).unwrap_or_default();
        assert!(pack("e/1", &files, b"{}", to).is_ok());
        std::fs::read(to).unwrap_or_default()
    }

    #[test]
    fn same_files_same_bytes_and_sorted_entries() {
        let tmp = std::env::temp_dir().join(format!("vyasa-pack-{}", std::process::id()));
        let dir = tmp.join("v");
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(std::fs::create_dir_all(dir.join("pages/a")).is_ok());
        assert!(std::fs::write(dir.join("pages/a/b.html"), "<p>b</p>").is_ok());
        assert!(std::fs::write(dir.join("nav.json"), "{}").is_ok());
        assert!(std::fs::write(dir.join("manifest.json"), "old").is_ok());
        let names: Vec<String> = files(&dir)
            .unwrap_or_default()
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(names, ["nav.json", "pages/a/b.html"]);
        let one = bundle(&dir, &tmp.join("1.tar.zst"));
        let two = bundle(&dir, &tmp.join("2.tar.zst"));
        assert!(!one.is_empty());
        assert_eq!(one, two);
        let tar = zstd::decode_all(one.as_slice()).unwrap_or_default();
        let mut archive = tar::Archive::new(tar.as_slice());
        let entries: Vec<(String, u64)> = archive
            .entries()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| {
                let h = e.header();
                (
                    e.path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                    h.mtime().unwrap_or(1),
                )
            })
            .collect();
        assert_eq!(
            entries,
            [
                ("e/1/manifest.json".to_owned(), 0),
                ("e/1/nav.json".to_owned(), 0),
                ("e/1/pages/a/b.html".to_owned(), 0)
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
