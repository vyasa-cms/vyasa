//! Webhook hints waiting for the sync task.
//!
//! Every push keeps a key of its own. With one shared key, a push that
//! arrived while a sync ran was forgotten: the sync had already looked up its
//! commits, and it cleared the key when it finished.

use crate::sync::Env;
use sha2::{Digest, Sha256};

/// Key prefix of the waiting hints. A hint stored before 0.1.20 is under the
/// prefix itself.
const PREFIX: &str = "sync/pending";
/// The hint that names no commit: ask GitHub for the newest.
const REFRESH: &str = "refresh";
/// When the last task run started, in milliseconds.
pub const LAST_RUN_KEY: &str = "sync/last-run-ms";
/// Most keys the hints take. Past it, the pushes
/// between two task runs share one key.
const MAX_WAITING: usize = 100;

/// The hints one task run found waiting when it started.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pending {
    keys: Vec<String>,
    hint: Option<String>,
}

impl Pending {
    /// Reads the waiting hints. Call it before looking up any commit: what
    /// [`Pending::done`] clears is what was waiting here.
    pub fn read<E: Env>(env: &mut E) -> Result<Self, String> {
        let keys = env.kv_list(PREFIX)?;
        let hint = match keys.as_slice() {
            [] => None,
            [one] => {
                let value = env.kv_get(one)?.filter(|v| !v.is_empty());
                let last_run = env.kv_get(LAST_RUN_KEY)?;
                // A hint the last run already saw is there again because that
                // run did not finish or could not clear it. Newer commits may
                // have been imported since, so its own commit is not trusted.
                let seen = last_run
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|run| recorded_ms(one).is_none_or(|at| at <= run));
                value.map(|v| if seen { REFRESH.to_owned() } else { v })
            }
            // Pushes can arrive out of order, so none of several commits is
            // known to be the newest.
            _ => Some(REFRESH.to_owned()),
        };
        Ok(Self { keys, hint })
    }

    /// Whether a push waits for a sync.
    pub fn waiting(&self) -> bool {
        self.hint.is_some()
    }

    /// The commit to sync, or `refresh`.
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// Clears the hints this run found, and no later one.
    ///
    /// # Errors
    /// The first refused delete. That hint stays, and the next run reads it again.
    pub fn done<E: Env>(&self, env: &mut E) -> Result<(), String> {
        let mut result = Ok(());
        for k in &self.keys {
            result = result.and(env.kv_delete(k));
        }
        result
    }
}

/// When the hint under `key` was recorded; `None` for a key without a time.
fn recorded_ms(key: &str) -> Option<u64> {
    let (at, _) = key
        .strip_prefix(PREFIX)?
        .strip_prefix('/')?
        .split_once('-')?;
    at.parse().ok()
}

/// Keeps the hint `value` of one verified push with body `delivery`.
pub fn record<E: Env>(env: &mut E, delivery: &str, value: &str) -> Result<(), String> {
    // A refused list must not lose the push, so it counts as room left.
    if env
        .kv_list(PREFIX)
        .is_ok_and(|keys| keys.len() >= MAX_WAITING)
    {
        // The shared key is named after the last run's start. A run lists the
        // hints, then notes its start, then looks up its commits: a push it
        // may have missed therefore gets a key that run does not clear.
        if let Ok(run) = env.kv_get(LAST_RUN_KEY) {
            let run = run.unwrap_or_default();
            return env.kv_set(&format!("{PREFIX}/more-{run}"), REFRESH);
        }
    }
    let digest: String = Sha256::digest(delivery.as_bytes())
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect();
    env.kv_set(&format!("{PREFIX}/{:013}-{digest}", env.now_ms()), value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{Entry, Managed, Put, Reply};
    use std::collections::BTreeMap;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    /// Key-value storage and a clock; the rest of [`Env`] is never called.
    #[derive(Default)]
    struct Store {
        kv: BTreeMap<String, String>,
        now: u64,
        refuse_reads: bool,
        refuse_deletes: bool,
        /// The one key whose delete is refused.
        keep: Option<String>,
    }

    impl Env for Store {
        fn get(&mut self, _: &str, _: &[(&str, String)]) -> Result<Reply, String> {
            Err("not used".to_owned())
        }
        fn now_ms(&self) -> u64 {
            self.now
        }
        fn kv_get(&mut self, key: &str) -> Result<Option<String>, String> {
            if self.refuse_reads {
                return Err(crate::sync::QUOTA_EXCEEDED.to_owned());
            }
            Ok(self.kv.get(key).cloned())
        }
        fn kv_set(&mut self, key: &str, value: &str) -> Result<(), String> {
            self.kv.insert(key.to_owned(), value.to_owned());
            Ok(())
        }
        fn kv_delete(&mut self, key: &str) -> Result<(), String> {
            if self.refuse_deletes || self.keep.as_deref() == Some(key) {
                return Err(crate::sync::QUOTA_EXCEEDED.to_owned());
            }
            self.kv.remove(key);
            Ok(())
        }
        fn kv_list(&mut self, prefix: &str) -> Result<Vec<String>, String> {
            if self.refuse_reads {
                return Err(crate::sync::QUOTA_EXCEEDED.to_owned());
            }
            Ok(self
                .kv
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect())
        }
        fn put_entry(&mut self, _: &Entry) -> Result<Put, String> {
            Err("not used".to_owned())
        }
        fn list_managed(&mut self) -> Result<Vec<Managed>, String> {
            Err("not used".to_owned())
        }
        fn delete_entry(&mut self, _: &str) -> Result<(), String> {
            Err("not used".to_owned())
        }
    }

    #[test]
    fn a_push_during_a_sync_waits_for_the_next_run() {
        // Two pushes that both store "refresh", and two with their commits.
        for (first, second) in [("refresh", "refresh"), (A, B)] {
            let mut s = Store::default();
            record(&mut s, "push one", first).unwrap();
            let run = Pending::read(&mut s).unwrap();
            assert_eq!(run.hint(), Some(first));
            // The run has looked up its commits by now.
            s.now += 5_000;
            record(&mut s, "push two", second).unwrap();
            run.done(&mut s).unwrap();
            let next = Pending::read(&mut s).unwrap();
            assert!(next.waiting(), "the second push was forgotten");
            assert_eq!(next.hint(), Some(second));
            next.done(&mut s).unwrap();
            assert!(!Pending::read(&mut s).unwrap().waiting());
            assert!(s.kv.is_empty(), "{:?}", s.kv);
        }
    }

    #[test]
    fn several_hints_ask_for_the_newest_commit() {
        let mut s = Store::default();
        record(&mut s, "push one", A).unwrap();
        record(&mut s, "push two", B).unwrap();
        let p = Pending::read(&mut s).unwrap();
        assert_eq!(p.hint(), Some(REFRESH));
        p.done(&mut s).unwrap();
        assert!(s.kv.is_empty(), "{:?}", s.kv);
    }

    #[test]
    fn a_hint_of_an_older_version_is_read_and_cleared() {
        let mut s = Store::default();
        s.kv.insert(PREFIX.to_owned(), A.to_owned());
        let p = Pending::read(&mut s).unwrap();
        assert_eq!(p.hint(), Some(A));
        p.done(&mut s).unwrap();
        assert!(s.kv.is_empty(), "{:?}", s.kv);
    }

    #[test]
    fn a_flood_of_pushes_keeps_a_bounded_number_of_keys() {
        let mut s = Store::default();
        for i in 0..3 * MAX_WAITING {
            s.now += 1;
            record(&mut s, &format!("push {i}"), A).unwrap();
        }
        assert_eq!(s.kv.len(), MAX_WAITING + 1);
        assert_eq!(Pending::read(&mut s).unwrap().hint(), Some(REFRESH));
    }

    #[test]
    fn a_push_during_a_sync_after_a_flood_waits_for_the_next_run() {
        let mut s = Store::default();
        for i in 0..=MAX_WAITING {
            s.now += 1;
            record(&mut s, &format!("push {i}"), A).unwrap();
        }
        let run = Pending::read(&mut s).unwrap();
        // The task notes its start before it looks up a commit.
        s.now += 1;
        let now = s.now.to_string();
        s.kv_set(LAST_RUN_KEY, &now).unwrap();
        s.now += 5_000;
        record(&mut s, "late push", B).unwrap();
        run.done(&mut s).unwrap();
        let next = Pending::read(&mut s).unwrap();
        assert_eq!(next.hint(), Some(REFRESH), "the late push was forgotten");
        next.done(&mut s).unwrap();
        assert!(!Pending::read(&mut s).unwrap().waiting());
    }

    #[test]
    fn a_hint_that_cannot_be_cleared_is_reported() {
        let mut s = Store::default();
        record(&mut s, "push one", A).unwrap();
        let run = Pending::read(&mut s).unwrap();
        s.refuse_deletes = true;
        assert!(run.done(&mut s).is_err());
    }

    #[test]
    fn a_hint_left_by_a_partly_failed_cleanup_asks_for_the_newest_commit() {
        let mut s = Store::default();
        record(&mut s, "push one", A).unwrap();
        s.now += 1_000;
        record(&mut s, "push two", B).unwrap();
        let run = Pending::read(&mut s).unwrap();
        s.now += 1_000;
        let now = s.now.to_string();
        s.kv_set(LAST_RUN_KEY, &now).unwrap();
        s.keep = s.kv.keys().find(|k| k.starts_with(PREFIX)).cloned();
        assert!(run.done(&mut s).is_err());
        // The older commit is what is left; importing it would undo B.
        let next = Pending::read(&mut s).unwrap();
        assert_eq!(next.hint(), Some(REFRESH));
        s.keep = None;
        next.done(&mut s).unwrap();
        // A push after that run still names its own commit.
        s.now += 1_000;
        record(&mut s, "push three", B).unwrap();
        assert_eq!(Pending::read(&mut s).unwrap().hint(), Some(B));
    }

    #[test]
    fn a_push_is_kept_when_the_keys_cannot_be_counted() {
        let mut s = Store {
            refuse_reads: true,
            ..Store::default()
        };
        record(&mut s, "push one", A).unwrap();
        assert!(Pending::read(&mut s).is_err());
        s.refuse_reads = false;
        assert_eq!(Pending::read(&mut s).unwrap().hint(), Some(A));
    }
}
