//! Test bundles: a manifest with its id and a `tar.zst` packed the builder's way (feature `test-util`).
#![allow(
    clippy::expect_used,
    missing_docs,
    reason = "test support: a broken test bundle is a test bug"
)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::manifest::{bundle_id_of, sorted, FORMAT};

/// The manifest `v` with its `bundle_id` filled in, in the builder's bytes.
#[must_use]
pub fn with_id(mut v: Value) -> Vec<u8> {
    let id = bundle_id_of(&v).expect("object");
    v["bundle_id"] = json!(id);
    (serde_json::to_string_pretty(&sorted(v)).expect("json") + "\n").into_bytes()
}

/// A bundle of `engine/<slug>` with `files` (path below the version folder, text) and one page per
/// `pages/<p>.html`. Returns the `bundle_id` and the archive bytes.
#[must_use]
pub fn bundle(slug: &str, files: &[(&str, &str)]) -> (String, Vec<u8>) {
    let manifest = manifest_for(slug, files);
    let id = serde_json::from_slice::<Value>(&manifest).expect("json")["bundle_id"]
        .as_str()
        .expect("id")
        .to_owned();
    let root = format!("engine/{slug}");
    let mut entries: Vec<(String, Vec<u8>)> = files
        .iter()
        .map(|(p, t)| (format!("{root}/{p}"), t.as_bytes().to_vec()))
        .collect();
    entries.push((format!("{root}/manifest.json"), manifest));
    (id, pack(&entries))
}

/// The manifest bytes for `files` of `engine/<slug>`.
#[must_use]
pub fn manifest_for(slug: &str, files: &[(&str, &str)]) -> Vec<u8> {
    let listed: Vec<Value> = files
        .iter()
        .map(|(p, t)| json!({"path": p, "size": t.len(), "sha256": hex::encode(Sha256::digest(t.as_bytes()))}))
        .collect();
    let pages: Vec<Value> = files
        .iter()
        .filter_map(|(p, _)| p.strip_prefix("pages/")?.strip_suffix(".html"))
        .map(|p| json!({"path": if p == "_root" { "" } else { p }, "title": p}))
        .collect();
    let total: usize = files.iter().map(|(_, t)| t.len()).sum();
    with_id(json!({
        "format": FORMAT, "bundle_id": "", "product": "engine", "version": slug.replace('-', "."),
        "version_slug": slug, "label": slug, "source": {"repo": "r", "ref": "v", "commit": "c"},
        "page_count": pages.len(), "total_bytes": total, "pages": pages, "files": listed,
    }))
}

/// `entries` (archive path, bytes) as a tar compressed with zstd, in the order given.
#[must_use]
pub fn pack(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (path, bytes) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(bytes.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(0);
        tar.append_data(&mut h, path, bytes.as_slice())
            .expect("append");
    }
    let tar = tar.into_inner().expect("tar");
    zstd::encode_all(tar.as_slice(), 3).expect("zstd")
}
