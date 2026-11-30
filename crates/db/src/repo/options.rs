//! Options repository (typed JSONB key-value), with a read cache.
//!
//! Option reads are the most frequent query on a public page (site
//! address, title, permalink pattern, per-page count, ...), so `get`
//! answers from a cache shared by the clones of one repo. An entry is
//! dropped when this process writes any option (after the commit), when
//! [`invalidate_cache`] runs (the event bus calls it for an option change
//! relayed from another instance), and at the latest after [`CACHE_TTL`]
//! (a write that bypasses both, such as a restore).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::PgPool;
use vyasa_common::AppError;

/// The longest a cached option read is served without a refresh.
pub const CACHE_TTL: Duration = Duration::from_secs(10);

/// Bumped on every option write seen by this process; a cache filled
/// under an older generation is empty.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Drops every cached option read in this process (every repo).
pub fn invalidate_cache() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
}

fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// Cached reads: `None` caches a missing key.
#[derive(Debug, Default)]
struct ReadCache {
    generation: u64,
    entries: HashMap<String, (Option<Value>, Instant)>,
}

impl ReadCache {
    /// The cached read of `key`, if it is from generation `current` and
    /// younger than [`CACHE_TTL`] at `now`; the inner `None` is a cached
    /// missing key.
    #[expect(
        clippy::option_option,
        reason = "outer: cached or not; inner: the key exists or not"
    )]
    fn lookup(&mut self, key: &str, current: u64, now: Instant) -> Option<Option<Value>> {
        if self.generation != current {
            self.entries.clear();
            self.generation = current;
            return None;
        }
        match self.entries.get(key) {
            Some((value, at)) if now.saturating_duration_since(*at) < CACHE_TTL => {
                Some(value.clone())
            }
            _ => None,
        }
    }

    /// Keeps a read made under generation `read_at`, unless a newer
    /// generation has been seen since (the value may predate a write).
    fn store(&mut self, key: &str, value: Option<Value>, read_at: u64, now: Instant) {
        if read_at < self.generation {
            return;
        }
        if read_at > self.generation {
            self.entries.clear();
            self.generation = read_at;
        }
        self.entries.insert(key.to_owned(), (value, now));
    }
}

/// Data access for the `options` table.
#[derive(Clone, Debug)]
pub struct OptionsRepo {
    pool: PgPool,
    cache: Arc<Mutex<ReadCache>>,
}

impl OptionsRepo {
    /// Creates a repo bound to `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            cache: Arc::default(),
        }
    }

    /// Published posts whose addresses may change with site settings.
    /// # Errors
    /// Returns a database error on failure.
    pub async fn published_posts(&self) -> Result<Vec<crate::content_models::PostRow>, AppError> {
        sqlx::query_as(
            "SELECT *, type AS post_type FROM posts WHERE status = 'published' AND type = 'post'",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| AppError::db(e.to_string()))
    }

    /// Saves a setting and its address redirects atomically.
    /// # Errors
    /// Returns a database error on failure; nothing is committed.
    pub async fn set_with_redirects(
        &self,
        key: &str,
        value: &Value,
        redirects: &[(String, String)],
    ) -> Result<(), AppError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| AppError::db(e.to_string()))?;
        for (from, to) in redirects {
            sqlx::query("DELETE FROM redirects WHERE from_path = $1")
                .bind(to)
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::db(e.to_string()))?;
            sqlx::query("UPDATE redirects SET to_path = $2 WHERE to_path = $1")
                .bind(from)
                .bind(to)
                .execute(&mut *tx)
                .await
                .map_err(|e| AppError::db(e.to_string()))?;
            sqlx::query("INSERT INTO redirects (from_path, to_path) VALUES ($1, $2) ON CONFLICT (from_path) DO UPDATE SET to_path = $2").bind(from).bind(to).execute(&mut *tx).await.map_err(|e| AppError::db(e.to_string()))?;
        }
        sqlx::query("INSERT INTO options (key, value) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = now()")
            .bind(key).bind(value).execute(&mut *tx).await.map_err(|e| AppError::db(e.to_string()))?;
        let committed = tx.commit().await.map_err(|e| AppError::db(e.to_string()));
        // After the commit, so no read can cache the old value under the
        // new generation; also on a failed commit, whose outcome is unknown.
        invalidate_cache();
        committed
    }

    /// Fetches an option value by key.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] when missing, [`AppError::Db`] on failure.
    pub async fn get(&self, key: &str) -> Result<Value, AppError> {
        let read_at = generation();
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .lookup(key, read_at, Instant::now());
        let value = if let Some(value) = cached {
            value
        } else {
            let value = sqlx::query_scalar::<_, Value>("SELECT value FROM options WHERE key = $1")
                .bind(key)
                .fetch_optional(&self.pool)
                .await
                .map_err(|err| AppError::db(format!("option get failed: {err}")))?;
            self.cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .store(key, value.clone(), read_at, Instant::now());
            value
        };
        value.ok_or_else(|| AppError::not_found("option", key))
    }

    /// Fetches an option or returns `default` when missing.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn get_or_default(&self, key: &str, default: Value) -> Result<Value, AppError> {
        match self.get(key).await {
            Ok(value) => Ok(value),
            Err(AppError::NotFound { .. }) => Ok(default),
            Err(err) => Err(err),
        }
    }

    /// Sets an option (upsert).
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn set(&self, key: &str, value: &Value) -> Result<(), AppError> {
        let written = sqlx::query(
            "INSERT INTO options (key, value) VALUES ($1, $2)
             ON CONFLICT (key) DO UPDATE SET value = $2, updated_at = now()",
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await
        .map_err(|err| AppError::db(format!("option set failed: {err}")));
        // After the write (see `set_with_redirects`), whatever its result.
        invalidate_cache();
        written.map(|_| ())
    }

    /// The capability names of the custom role `slug`, or `None` when
    /// there is no such role: what validating an option that names a role
    /// needs to know.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Db`] on database failure.
    pub async fn custom_role_capabilities(
        &self,
        slug: &str,
    ) -> Result<Option<Vec<String>>, AppError> {
        sqlx::query_scalar("SELECT capabilities FROM roles WHERE slug = $1")
            .bind(slug)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| AppError::db(format!("role lookup failed: {err}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_is_served_until_the_ttl() {
        let mut cache = ReadCache::default();
        let t0 = Instant::now();
        assert_eq!(cache.lookup("k", 0, t0), None);
        cache.store("k", Some(Value::from(1)), 0, t0);
        cache.store("gone", None, 0, t0);
        assert_eq!(cache.lookup("k", 0, t0), Some(Some(Value::from(1))));
        assert_eq!(
            cache.lookup("gone", 0, t0),
            Some(None),
            "a missing key is cached too"
        );
        let later = t0 + CACHE_TTL;
        assert_eq!(cache.lookup("k", 0, later), None);
    }

    #[test]
    fn a_new_generation_empties_the_cache() {
        let mut cache = ReadCache::default();
        let t0 = Instant::now();
        cache.store("k", Some(Value::from(1)), 3, t0);
        assert_eq!(cache.lookup("k", 4, t0), None);
        // Stored again under 4: kept.
        cache.store("k", Some(Value::from(2)), 4, t0);
        assert_eq!(cache.lookup("k", 4, t0), Some(Some(Value::from(2))));
    }

    #[test]
    fn a_read_from_before_a_write_is_not_kept() {
        let mut cache = ReadCache::default();
        let t0 = Instant::now();
        // A read started under generation 1, a write moved it to 2 and a
        // newer read was stored first: the older value is dropped.
        cache.store("k", Some(Value::from("new")), 2, t0);
        cache.store("k", Some(Value::from("old")), 1, t0);
        assert_eq!(cache.lookup("k", 2, t0), Some(Some(Value::from("new"))));
    }

    #[test]
    fn invalidating_moves_the_generation() {
        let before = generation();
        invalidate_cache();
        assert!(generation() > before);
    }
}
