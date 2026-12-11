//! Cold nodes: unpacking the active bundles from storage in the background, the latest channels first, two at a time.
//! The rest of the site serves meanwhile; a docs request for a bundle not unpacked yet is handed off (stages 1-4).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use vyasa_common::AppError;

use super::cache::Cache;
use super::unpack::unpack;
use crate::media::storage::StorageBackend;

/// How many bundles unpack at once, the boot warm-up and request-started unpacks together.
pub const PARALLEL: usize = 2;

/// How long a bundle whose fetch or unpack failed for another reason than a refusal waits before the next try.
pub const RETRY_AFTER: Duration = Duration::from_secs(60);

/// How long a refused bundle waits before the next try. The id names the manifest, not the bytes storage returned:
/// an archive read while it was being rewritten, or replaced by an operator, can unpack later.
pub const RETRY_REFUSED_AFTER: Duration = Duration::from_secs(3600);

/// Where a bundle's archive is kept in the media storage.
#[must_use]
pub fn storage_path(bundle_id: &str) -> String {
    format!("docs-bundles/{bundle_id}.tar.zst")
}

/// Why a bundle did not unpack, kept so a request does not start the same failing unpack again.
#[derive(Debug, Clone)]
struct Failure {
    /// A refused bundle, tried again only after the long backoff ([`RETRY_REFUSED_AFTER`]).
    refused: bool,
    message: String,
    at: Instant,
}

impl Failure {
    fn of(e: &AppError) -> Self {
        match e {
            AppError::Validation { message } => Self {
                refused: true,
                message: message.clone(),
                at: Instant::now(),
            },
            other => Self {
                refused: false,
                message: other.to_string(),
                at: Instant::now(),
            },
        }
    }

    fn error(&self, wait: Duration) -> AppError {
        let note = format!("(the next try is at most {} s after it)", wait.as_secs());
        if self.refused {
            AppError::validation(format!("{} {note}", self.message))
        } else {
            AppError::internal_msg(format!("{} {note}", self.message))
        }
    }
}

#[derive(Debug, Default)]
struct State {
    running: HashSet<String>,
    failed: HashMap<String, Failure>,
}

/// The bundles being unpacked now (for the status route), the failures remembered, and the gate every unpack of
/// this node goes through.
#[derive(Debug)]
pub struct Unpacking {
    state: Mutex<State>,
    gate: Arc<Semaphore>,
    retry_after: Duration,
    retry_refused_after: Duration,
}

impl Default for Unpacking {
    fn default() -> Self {
        Self::with_retry(RETRY_AFTER, RETRY_REFUSED_AFTER)
    }
}

/// What [`Unpacking::start`] found.
enum Start<'a> {
    /// This call unpacks; the guard ends the claim when dropped, a cancelled unpack included.
    Claimed(Running<'a>),
    /// Another call is unpacking it.
    Running,
    /// It failed recently (or was refused): this error, without a fetch.
    Failed(AppError),
}

/// A claim on one bundle id and one unpack slot, for work that unpacks a bundle outside [`ensure`] (the verify job's
/// archive check). While it is held no other claim or [`ensure`] unpacks that bundle, and it counts against
/// [`PARALLEL`]; dropping it releases both.
#[derive(Debug)]
pub struct Claim<'a> {
    _running: Running<'a>,
    _permit: OwnedSemaphorePermit,
}

/// The claim on one bundle id; dropping it marks the bundle as no longer being unpacked.
#[derive(Debug)]
struct Running<'a> {
    unpacking: &'a Unpacking,
    id: String,
}

impl Running<'_> {
    /// Ends the claim with `result`, remembering a failure.
    fn finish(self, result: &Result<(), AppError>) {
        if let Err(e) = result {
            self.unpacking
                .lock()
                .failed
                .insert(self.id.clone(), Failure::of(e));
        }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.unpacking.lock().running.remove(&self.id);
    }
}

impl Unpacking {
    /// An `Unpacking` that retries a refusal after `retry_refused_after` and any other failure after `retry_after`.
    #[must_use]
    pub fn with_retry(retry_after: Duration, retry_refused_after: Duration) -> Self {
        Self {
            state: Mutex::default(),
            gate: Arc::new(Semaphore::new(PARALLEL)),
            retry_after,
            retry_refused_after,
        }
    }

    /// How long `f` waits before the next try.
    fn wait_for(&self, f: &Failure) -> Duration {
        if f.refused {
            self.retry_refused_after
        } else {
            self.retry_after
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Takes every unpack slot, so no unpack of this node runs until the returned permit is dropped (the boot sweep
    /// holds it: an unpack beside it could have its new folder removed).
    ///
    /// # Errors
    /// An internal error when the gate is closed.
    pub async fn hold_all(&self) -> Result<OwnedSemaphorePermit, AppError> {
        Arc::clone(&self.gate)
            .acquire_many_owned(u32::try_from(PARALLEL).unwrap_or(u32::MAX))
            .await
            .map_err(|e| AppError::internal_msg(format!("docs bundle unpack gate: {e}")))
    }

    /// Claims `bundle_id` and waits for an unpack slot ([`Claim`]); `None` when the bundle is being unpacked or claimed
    /// now. A remembered unpack failure does not stop a claim: the claimant reads the archive itself.
    ///
    /// # Errors
    /// An internal error when the gate is closed.
    pub async fn claim(&self, bundle_id: &str) -> Result<Option<Claim<'_>>, AppError> {
        if !self.lock().running.insert(bundle_id.to_owned()) {
            return Ok(None);
        }
        let running = Running {
            unpacking: self,
            id: bundle_id.to_owned(),
        };
        let permit = Arc::clone(&self.gate)
            .acquire_owned()
            .await
            .map_err(|e| AppError::internal_msg(format!("docs bundle unpack gate: {e}")))?;
        Ok(Some(Claim {
            _running: running,
            _permit: permit,
        }))
    }

    /// Whether `bundle_id` is being unpacked.
    #[must_use]
    pub fn contains(&self, bundle_id: &str) -> bool {
        self.lock().running.contains(bundle_id)
    }

    /// Whether `bundle_id` failed and is not to be tried again yet.
    #[must_use]
    pub fn waits_after_failure(&self, bundle_id: &str) -> bool {
        self.lock()
            .failed
            .get(bundle_id)
            .is_some_and(|f| f.at.elapsed() < self.wait_for(f))
    }

    /// Claims `bundle_id` for an unpack, unless it is running or failed too recently to try again.
    fn start(&self, bundle_id: &str) -> Start<'_> {
        let mut state = self.lock();
        if let Some(f) = state.failed.get(bundle_id) {
            let wait = self.wait_for(f);
            if f.at.elapsed() < wait {
                return Start::Failed(f.error(wait));
            }
            state.failed.remove(bundle_id);
        }
        if !state.running.insert(bundle_id.to_owned()) {
            return Start::Running;
        }
        Start::Claimed(Running {
            unpacking: self,
            id: bundle_id.to_owned(),
        })
    }
}

/// Fetches `bundle_id` from `storage` and unpacks it into `cache`, unless it is unpacked or being unpacked. The
/// unpack waits for one of the [`PARALLEL`] slots it shares with [`warm`]. A bundle that was refused is not fetched
/// again for [`RETRY_REFUSED_AFTER`] (its refusal is returned); one that failed otherwise for [`RETRY_AFTER`].
///
/// # Errors
/// The storage error, or the refusal or write error of the unpack, or the one remembered.
pub async fn ensure(
    bundle_id: &str,
    storage: &dyn StorageBackend,
    cache: &Arc<Cache>,
    unpacking: &Unpacking,
) -> Result<(), AppError> {
    ensure_with(bundle_id, storage, cache, unpacking, None).await
}

async fn ensure_with(
    bundle_id: &str,
    storage: &dyn StorageBackend,
    cache: &Arc<Cache>,
    unpacking: &Unpacking,
    permit: Option<OwnedSemaphorePermit>,
) -> Result<(), AppError> {
    if cache.is_unpacked(bundle_id) {
        return Ok(());
    }
    let running = match unpacking.start(bundle_id) {
        Start::Claimed(r) => r,
        Start::Running => return Ok(()),
        Start::Failed(e) => return Err(e),
    };
    let _permit = match permit {
        Some(p) => p,
        None => Arc::clone(&unpacking.gate)
            .acquire_owned()
            .await
            .map_err(|e| AppError::internal_msg(format!("docs bundle unpack gate: {e}")))?,
    };
    // Unpacked by another node's folder or an operator while this one waited for a slot.
    if cache.is_unpacked(bundle_id) {
        return Ok(());
    }
    let result = fetch_and_unpack(bundle_id, storage, cache).await;
    running.finish(&result);
    result
}

async fn fetch_and_unpack(
    bundle_id: &str,
    storage: &dyn StorageBackend,
    cache: &Arc<Cache>,
) -> Result<(), AppError> {
    // The whole archive in memory: the storage backends offer no size check before a get; a bundle is about 60 MB.
    let bytes = storage.get(&storage_path(bundle_id)).await?;
    let cache = Arc::clone(cache);
    let id = bundle_id.to_owned();
    tokio::task::spawn_blocking(move || {
        unpack(bytes.as_slice(), cache.dir(), Some(&id)).map(|_| ())
    })
    .await
    .map_err(|e| AppError::internal_msg(format!("docs bundle unpack task: {e}")))?
}

/// Unpacks every bundle of `order` that is not unpacked yet, through the [`PARALLEL`] slots of `unpacking`, in that
/// order. Returns the failures by bundle id; one failure does not stop the others.
pub async fn warm(
    order: Vec<String>,
    storage: Arc<dyn StorageBackend>,
    cache: Arc<Cache>,
    unpacking: Arc<Unpacking>,
) -> Vec<(String, AppError)> {
    let mut tasks = Vec::new();
    for id in order {
        if cache.is_unpacked(&id) {
            continue;
        }
        // Acquired here, in order, so the latest channels start first.
        let Ok(permit) = Arc::clone(&unpacking.gate).acquire_owned().await else {
            break;
        };
        let (storage, cache, unpacking) = (
            Arc::clone(&storage),
            Arc::clone(&cache),
            Arc::clone(&unpacking),
        );
        tasks.push(tokio::spawn(async move {
            let r = ensure_with(&id, storage.as_ref(), &cache, &unpacking, Some(permit)).await;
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
        let unpacking = Unpacking::with_retry(Duration::ZERO, RETRY_REFUSED_AFTER);
        let id = "a".repeat(64);
        let Start::Claimed(claim) = unpacking.start(&id) else {
            panic!("claimed");
        };
        assert!(unpacking.contains(&id));
        // Not fetched (the store is empty, so a fetch would fail).
        ensure(&id, &storage, &cache, &unpacking)
            .await
            .expect("skipped");
        drop(claim);
        assert!(!unpacking.contains(&id));
        assert!(ensure(&id, &storage, &cache, &unpacking).await.is_err());
        assert!(!unpacking.contains(&id));
    }

    /// A store that counts its gets.
    struct Counting {
        inner: LocalFsBackend,
        gets: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl StorageBackend for Counting {
        async fn put(&self, path: &str, bytes: &[u8]) -> Result<(), AppError> {
            self.inner.put(path, bytes).await
        }
        async fn get(&self, path: &str) -> Result<Vec<u8>, AppError> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.get(path).await
        }
        async fn delete(&self, path: &str) -> Result<(), AppError> {
            self.inner.delete(path).await
        }
        fn kind(&self) -> vyasa_db::content_models::MediaStorage {
            self.inner.kind()
        }
    }

    fn counting(dir: &std::path::Path) -> Counting {
        Counting {
            inner: LocalFsBackend::new(dir),
            gets: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn gets(c: &Counting) -> usize {
        c.gets.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[tokio::test]
    async fn a_refused_bundle_is_fetched_once() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let storage = counting(store_dir.path());
        let (_, wrong) = bundle("9-9", &[]);
        let liar = "f".repeat(64);
        storage
            .put(&storage_path(&liar), &wrong)
            .await
            .expect("put");
        let cache = Arc::new(Cache::new(cache_dir.path()));
        // With the default long backoff a refusal stays, even when other failures are retried at once.
        let unpacking = Unpacking::with_retry(Duration::ZERO, RETRY_REFUSED_AFTER);
        for _ in 0..2 {
            let err = ensure(&liar, &storage, &cache, &unpacking)
                .await
                .expect_err("refused");
            assert!(matches!(err, AppError::Validation { .. }), "{err}");
        }
        assert_eq!(gets(&storage), 1);
        assert!(!unpacking.contains(&liar));
        assert!(unpacking.waits_after_failure(&liar));
        let err = ensure(&liar, &storage, &cache, &unpacking)
            .await
            .expect_err("remembered");
        assert!(err.to_string().contains("3600 s"), "{err}");
    }

    #[tokio::test]
    async fn a_refused_bundle_is_fetched_again_after_the_long_backoff() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let storage = counting(store_dir.path());
        let (id, bytes) = bundle(
            "0-1",
            &[("pages/_root.html", "r"), ("pages/_root.json", "{}")],
        );
        // A short archive, as a fetch during a rewrite of the object reads it.
        storage
            .put(&storage_path(&id), &bytes[..bytes.len() / 2])
            .await
            .expect("put");
        let cache = Arc::new(Cache::new(cache_dir.path()));
        let unpacking = Unpacking::with_retry(RETRY_AFTER, Duration::ZERO);
        let err = ensure(&id, &storage, &cache, &unpacking)
            .await
            .expect_err("refused");
        assert!(matches!(err, AppError::Validation { .. }), "{err}");
        assert!(!unpacking.waits_after_failure(&id));
        // The right archive is stored under the same id: fetched again, unpacked.
        storage.put(&storage_path(&id), &bytes).await.expect("put");
        ensure(&id, &storage, &cache, &unpacking)
            .await
            .expect("unpacks");
        assert!(cache.is_unpacked(&id));
        assert_eq!(gets(&storage), 2);
    }

    #[tokio::test]
    async fn another_failure_waits_for_the_backoff() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let storage = counting(store_dir.path());
        let cache = Arc::new(Cache::new(cache_dir.path()));
        let (id, bytes) = bundle(
            "0-1",
            &[("pages/_root.html", "r"), ("pages/_root.json", "{}")],
        );
        let unpacking = Unpacking::default();
        // Not in the store yet: fails, and the next request within the backoff does not fetch.
        assert!(ensure(&id, &storage, &cache, &unpacking).await.is_err());
        let err = ensure(&id, &storage, &cache, &unpacking)
            .await
            .expect_err("remembered");
        assert!(err.to_string().contains("next try"), "{err}");
        assert_eq!(gets(&storage), 1);
        // Past the backoff it is fetched again and unpacks.
        let quick = Unpacking::with_retry(Duration::ZERO, RETRY_REFUSED_AFTER);
        assert!(ensure(&id, &storage, &cache, &quick).await.is_err());
        storage.put(&storage_path(&id), &bytes).await.expect("put");
        ensure(&id, &storage, &cache, &quick)
            .await
            .expect("unpacks");
        assert!(cache.is_unpacked(&id));
        assert_eq!(gets(&storage), 3);
    }

    #[tokio::test]
    async fn a_cancelled_unpack_releases_its_claim() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = tempfile::tempdir().expect("tempdir");
        let storage = LocalFsBackend::new(store_dir.path());
        let cache = Arc::new(Cache::new(cache_dir.path()));
        let unpacking = Unpacking::default();
        let id = "b".repeat(64);
        // Both slots taken, so the unpack waits for one and is dropped while it waits.
        let _held = Arc::clone(&unpacking.gate)
            .acquire_many_owned(u32::try_from(PARALLEL).expect("small"))
            .await
            .expect("permits");
        let waiting = ensure(&id, &storage, &cache, &unpacking);
        let timed_out = tokio::time::timeout(Duration::from_millis(50), waiting).await;
        assert!(timed_out.is_err());
        assert!(!unpacking.contains(&id));
    }
}
