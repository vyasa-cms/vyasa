//! Cold nodes: unpacking the active bundles from storage in the background, the latest channels first, two at a time.
//! The rest of the site serves meanwhile; a docs request for a bundle not unpacked yet is handed off (stages 1-4).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use tokio::sync::Semaphore;
use vyasa_common::AppError;

use super::cache::Cache;
use super::unpack::unpack;
use crate::media::storage::StorageBackend;

/// How many bundles unpack at once.
pub const PARALLEL: usize = 2;

/// Where a bundle's archive is kept in the media storage.
#[must_use]
pub fn storage_path(bundle_id: &str) -> String {
    format!("docs-bundles/{bundle_id}.tar.zst")
}

/// The bundles being unpacked now, for the status route.
#[derive(Debug, Default)]
pub struct Unpacking(Mutex<HashSet<String>>);

impl Unpacking {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether `bundle_id` is being unpacked.
    #[must_use]
    pub fn contains(&self, bundle_id: &str) -> bool {
        self.lock().contains(bundle_id)
    }

    /// Marks `bundle_id` as being unpacked; false when it already was.
    fn start(&self, bundle_id: &str) -> bool {
        self.lock().insert(bundle_id.to_owned())
    }

    fn done(&self, bundle_id: &str) {
        self.lock().remove(bundle_id);
    }
}

/// Fetches `bundle_id` from `storage` and unpacks it into `cache`, unless it is unpacked or being unpacked.
///
/// # Errors
/// The storage error, or the refusal or write error of the unpack.
pub async fn ensure(
    bundle_id: &str,
    storage: &dyn StorageBackend,
    cache: &Arc<Cache>,
    unpacking: &Unpacking,
) -> Result<(), AppError> {
    if cache.is_unpacked(bundle_id) || !unpacking.start(bundle_id) {
        return Ok(());
    }
    let result = fetch_and_unpack(bundle_id, storage, cache).await;
    unpacking.done(bundle_id);
    result
}

async fn fetch_and_unpack(
    bundle_id: &str,
    storage: &dyn StorageBackend,
    cache: &Arc<Cache>,
) -> Result<(), AppError> {
    let bytes = storage.get(&storage_path(bundle_id)).await?;
    let cache = Arc::clone(cache);
    let id = bundle_id.to_owned();
    tokio::task::spawn_blocking(move || {
        unpack(bytes.as_slice(), cache.dir(), Some(&id)).map(|_| ())
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("docs bundle unpack task: {e}")))?
}

/// Unpacks every bundle of `order` that is not unpacked yet, [`PARALLEL`] at a time, in that order. Returns the
/// failures by bundle id; one failure does not stop the others.
pub async fn warm(
    order: Vec<String>,
    storage: Arc<dyn StorageBackend>,
    cache: Arc<Cache>,
    unpacking: Arc<Unpacking>,
) -> Vec<(String, AppError)> {
    let gate = Arc::new(Semaphore::new(PARALLEL));
    let mut tasks = Vec::new();
    for id in order {
        if cache.is_unpacked(&id) {
            continue;
        }
        // Acquired here, in order, so the latest channels start first.
        let Ok(permit) = Arc::clone(&gate).acquire_owned().await else {
            break;
        };
        let (storage, cache, unpacking) = (
            Arc::clone(&storage),
            Arc::clone(&cache),
            Arc::clone(&unpacking),
        );
        tasks.push(tokio::spawn(async move {
            let r = ensure(&id, storage.as_ref(), &cache, &unpacking).await;
            drop(permit);
            r.err().map(|e| (id, e))
        }));
    }
    let mut failed = Vec::new();
    for t in tasks {
        match t.await {
            Ok(Some(f)) => failed.push(f),
            Ok(None) => {}
            Err(e) => failed.push((
                String::new(),
                AppError::internal_msg(format!("docs warm task: {e}")),
            )),
        }
    }
    for (id, e) in &failed {
        tracing::warn!(bundle_id = %id, error = %e, "docs bundle did not unpack");
    }
    failed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docs_bundles::test_bundle::bundle;
    use crate::media::storage::LocalFsBackend;

    #[tokio::test]
    async fn unpacks_what_is_missing_and_reports_failures() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let storage: Arc<dyn StorageBackend> = Arc::new(LocalFsBackend::new(store_dir.path()));
        let mut ids = Vec::new();
        for slug in ["0-1", "0-2", "0-3"] {
            let (id, bytes) = bundle(
                slug,
                &[("pages/_root.html", slug), ("pages/_root.json", "{}")],
            );
            storage.put(&storage_path(&id), &bytes).await.expect("put");
            ids.push(id);
        }
        // Stored under another bundle's name: refused, not served.
        let (_, wrong) = bundle("9-9", &[]);
        let liar = "f".repeat(64);
        storage
            .put(&storage_path(&liar), &wrong)
            .await
            .expect("put");
        let gone = "e".repeat(64);
        let cache = Arc::new(Cache::new(cache_dir.path()));
        let unpacking = Arc::new(Unpacking::default());
        let mut order = ids.clone();
        order.push(liar.clone());
        order.push(gone.clone());
        let failed = warm(order, storage, Arc::clone(&cache), Arc::clone(&unpacking)).await;
        for id in &ids {
            assert!(cache.is_unpacked(id));
            assert!(!unpacking.contains(id));
        }
        let mut bad: Vec<_> = failed.iter().map(|(id, _)| id.clone()).collect();
        bad.sort();
        let mut want = vec![liar.clone(), gone.clone()];
        want.sort();
        assert_eq!(bad, want);
        assert!(!cache.is_unpacked(&liar));
        assert!(!cache.is_unpacked(&gone));
    }

    #[tokio::test]
    async fn ensure_skips_a_bundle_being_unpacked() {
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let store_dir = tempfile::tempdir().expect("tempdir");
        let storage = LocalFsBackend::new(store_dir.path());
        let cache = Arc::new(Cache::new(cache_dir.path()));
        let unpacking = Unpacking::default();
        let id = "a".repeat(64);
        assert!(unpacking.start(&id));
        // Not fetched (the store is empty, so a fetch would fail).
        ensure(&id, &storage, &cache, &unpacking)
            .await
            .expect("skipped");
        unpacking.done(&id);
        assert!(ensure(&id, &storage, &cache, &unpacking).await.is_err());
        assert!(!unpacking.contains(&id));
    }
}
