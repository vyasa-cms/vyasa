//! Test sites for the docs bundle jobs ([`crate::docs_verify`], [`crate::docs_check`]): a database, a cache and a
//! storage folder, and bundles packed the builder's way.

use std::sync::Arc;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use vyasa_core::docs_bundles::manifest::{bundle_id_of, FORMAT};
use vyasa_core::docs_bundles::warm::storage_path;
use vyasa_core::media::storage::{LocalFsBackend, StorageBackend};
use vyasa_db::repo::{DocsBundlesRepo, NewDocsBundle};

use crate::public::docs_bundles::DocsBundles;

/// `files` of `engine/0-3` packed as the builder packs them, with a search corpus of one document per page whose
/// title is `title`. Returns the bundle id and the archive.
pub(crate) fn packed(files: &[(&str, &str)], title: &str) -> (String, Vec<u8>) {
    let pages: Vec<&str> = files
        .iter()
        .filter_map(|(p, _)| p.strip_prefix("pages/")?.strip_suffix(".html"))
        .collect();
    let corpus: String = pages
        .iter()
        .map(|p| {
            // The root page's path is empty, as the builder writes it.
            let id = if *p == "_root" { "" } else { p };
            json!({"id": id, "url": format!("/docs/engine/0-3/{p}"), "title": title, "body": "text"})
                .to_string()
                + "\n"
        })
        .collect();
    let mut all: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_owned(), (*t).to_owned()))
        .collect();
    // A test may bring its own corpus.
    if !all.iter().any(|(path, _)| path == "search/docs.jsonl") {
        all.push(("search/docs.jsonl".to_owned(), corpus));
    }
    // Every page has its `.json` beside it, as the builder writes it (an unpack refuses a page without one).
    for p in &pages {
        let meta = format!("pages/{p}.json");
        if !all.iter().any(|(path, _)| *path == meta) {
            all.push((meta, json!({"title": p}).to_string()));
        }
    }
    let listed: Vec<Value> = all
        .iter()
        .map(|(p, t)| json!({"path": p, "size": t.len(), "sha256": hex::encode(Sha256::digest(t.as_bytes()))}))
        .collect();
    let page_list: Vec<Value> = pages
        .iter()
        .map(|p| json!({"path": if *p == "_root" { "" } else { p }, "title": p}))
        .collect();
    let total: usize = all.iter().map(|(_, t)| t.len()).sum();
    let mut m = json!({
        "format": FORMAT, "bundle_id": "", "product": "engine", "version": "0.3", "version_slug": "0-3",
        "label": "0.3", "source": {"repo": "r", "ref": "v", "commit": "c"}, "page_count": pages.len(),
        "total_bytes": total, "pages": page_list, "files": listed,
    });
    let id = bundle_id_of(&m).expect("id");
    m["bundle_id"] = json!(id);
    all.push((
        "manifest.json".to_owned(),
        serde_json::to_string(&m).expect("json"),
    ));
    let mut tar = tar::Builder::new(Vec::new());
    for (p, t) in &all {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(t.len() as u64);
        h.set_mode(0o644);
        tar.append_data(&mut h, format!("engine/0-3/{p}"), t.as_bytes())
            .expect("append");
    }
    let tar = tar.into_inner().expect("tar");
    (id, zstd::encode_all(tar.as_slice(), 3).expect("zstd"))
}

pub(crate) struct Site {
    _db: vyasa_testkit::TestDb,
    _dirs: (tempfile::TempDir, tempfile::TempDir),
    pub(crate) docs: Arc<DocsBundles>,
    pub(crate) storage: LocalFsBackend,
}

pub(crate) async fn site() -> Site {
    let db = vyasa_testkit::TestDb::new().await;
    let cache = tempfile::tempdir().expect("tempdir");
    let store = tempfile::tempdir().expect("tempdir");
    let storage = LocalFsBackend::new(store.path());
    let docs = Arc::new(DocsBundles::new(
        cache.path().to_path_buf(),
        DocsBundlesRepo::new(db.pool().clone()),
    ));
    Site {
        _db: db,
        _dirs: (cache, store),
        docs,
        storage,
    }
}

/// Stores and records the archive as an import does.
pub(crate) async fn uploaded(site: &Site, id: &str, archive: &[u8]) {
    site.storage
        .put(&storage_path(id), archive)
        .await
        .expect("store");
    site.docs
        .repo
        .insert_bundle(&NewDocsBundle {
            bundle_id: id,
            product: "engine",
            version: "0.3",
            source_commit: "c",
            page_count: 1,
            bytes: 1,
            state: "uploaded",
        })
        .await
        .expect("row");
}

pub(crate) fn clean(html: &str) -> String {
    vyasa_themes::sanitize_docs_html(html)
}

pub(crate) async fn state(site: &Site, id: &str) -> String {
    site.docs
        .repo
        .bundle(id)
        .await
        .expect("db")
        .expect("row")
        .state
}
