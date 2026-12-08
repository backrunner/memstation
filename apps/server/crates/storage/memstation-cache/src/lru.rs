use std::borrow::Borrow;
use std::fmt;
use std::hash::Hash;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use lru::LruCache;
use parking_lot::Mutex;

use crate::clock::Clock;

/// Default maximum entry count when `max_entries == 0` is supplied to [`TtlLru::new`].
pub const DEFAULT_LRU_MAX_ENTRIES: usize = 1024;

struct LruEntry<V> {
    value: V,
    expires_at: Option<Instant>,
}

impl<V> LruEntry<V> {
    #[inline]
    fn is_expired(&self, now: Instant) -> bool {
        matches!(self.expires_at, Some(exp) if now >= exp)
    }
}

/// Generic thread-safe bounded LRU cache with per-entry TTL.
///
/// Backed by `parking_lot::Mutex<lru::LruCache<K, ...>>`.
/// Mirrors Go's `cache.LRU[K, V]`:
/// - `max_entries == 0` defaults to [`DEFAULT_LRU_MAX_ENTRIES`] (1024).
/// - `ttl.is_zero()` disables time-based expiration.
pub struct TtlLru<K, V> {
    inner: Mutex<LruCache<K, LruEntry<V>>>,
    ttl: Duration,
    clock: Clock,
}

impl<K, V> TtlLru<K, V>
where
    K: Eq + Hash,
{
    /// Constructs a bounded LRU cache.
    ///
    /// - `max_entries` defaults to [`DEFAULT_LRU_MAX_ENTRIES`] (1024) if `0`.
    /// - A zero `ttl` disables time-based expiration.
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self::with_clock(max_entries, ttl, Clock::system())
    }

    pub(crate) fn with_clock(max_entries: usize, ttl: Duration, clock: Clock) -> Self {
        let cap = NonZeroUsize::new(max_entries).unwrap_or_else(|| {
            NonZeroUsize::new(DEFAULT_LRU_MAX_ENTRIES).expect("default LRU capacity is non-zero")
        });
        let cache = if cap.get() <= 256 {
            LruCache::new(cap)
        } else {
            LruCache::sparse(cap)
        };
        Self {
            inner: Mutex::new(cache),
            ttl,
            clock,
        }
    }

    /// Retrieves a cloned value for `key`, promoting it to MRU if present and unexpired.
    ///
    /// If the entry exists but has expired, it is removed and `None` is returned.
    pub fn get<Q>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: Clone,
    {
        let mut cache = self.inner.lock();
        if let Some(entry) = cache.get(key) {
            if !self.ttl.is_zero() && entry.is_expired(self.clock.now()) {
                cache.pop(key);
                return None;
            }
            return Some(entry.value.clone());
        }
        None
    }

    /// Inserts or updates `key` with `value`, promoting it to MRU and resetting its TTL.
    ///
    /// If inserting a new key exceeds capacity, the least-recently-used entry is evicted.
    pub fn set(&self, key: K, value: V) {
        let expires_at = if self.ttl.is_zero() {
            None
        } else {
            self.clock.now().checked_add(self.ttl)
        };
        let mut cache = self.inner.lock();
        cache.put(key, LruEntry { value, expires_at });
    }

    /// Removes `key` from the cache, returning its value if it existed and had not expired.
    pub fn delete<Q>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let mut cache = self.inner.lock();
        let entry = cache.pop(key)?;
        if !self.ttl.is_zero() && entry.is_expired(self.clock.now()) {
            return None;
        }
        Some(entry.value)
    }

    /// Removes all entries from the cache.
    pub fn clear(&self) {
        self.inner.lock().clear();
    }

    /// Returns the number of entries currently stored (including uncollected expired entries).
    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    /// Returns `true` if the cache currently contains no entries.
    pub fn is_empty(&self) -> bool {
        self.inner.lock().is_empty()
    }

    /// Returns the maximum capacity of the cache.
    pub fn capacity(&self) -> usize {
        self.inner.lock().cap().get()
    }

    /// Returns the configured per-entry TTL (`Duration::ZERO` means no expiration).
    pub fn ttl(&self) -> Duration {
        self.ttl
    }
}

impl<K: Eq + Hash, V> fmt::Debug for TtlLru<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cache = self.inner.lock();
        f.debug_struct("TtlLru")
            .field("len", &cache.len())
            .field("capacity", &cache.cap().get())
            .field("ttl", &self.ttl)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;

    fn test_clock() -> (Arc<Mutex<Instant>>, Clock) {
        let now = Arc::new(Mutex::new(Instant::now()));
        let reader = Arc::clone(&now);
        let clock = Clock::mock(move || *reader.lock());
        (now, clock)
    }

    /// Direct port of Go's `TestLRUEvictionAndTTL`.
    #[test]
    fn eviction_and_ttl() {
        let (now, clock) = test_clock();
        let cache: TtlLru<String, i32> = TtlLru::with_clock(2, Duration::from_secs(60), clock);

        cache.set("a".to_owned(), 1);
        cache.set("b".to_owned(), 2);
        assert_eq!(cache.get("a"), Some(1));

        // Accessing "a" moved it to MRU, so inserting "c" must evict "b".
        cache.set("c".to_owned(), 3);
        assert_eq!(cache.get("b"), None, "expected b to be evicted");
        assert_eq!(cache.get("a"), Some(1), "expected a to survive");
        assert_eq!(cache.get("c"), Some(3), "expected c to survive");

        *now.lock() += Duration::from_secs(120);
        assert_eq!(cache.get("a"), None, "expected a to expire after ttl");
        assert_eq!(
            cache.len(),
            1,
            "expected expired entry 'a' to be removed, leaving only 'c'"
        );
    }

    #[test]
    fn update_existing_key_promotes_and_refreshes_ttl() {
        let (now, clock) = test_clock();
        let cache: TtlLru<String, i32> = TtlLru::with_clock(2, Duration::from_secs(60), clock);

        cache.set("a".to_owned(), 1);
        cache.set("b".to_owned(), 2);

        *now.lock() += Duration::from_secs(40);
        // Updating "a" refreshes its TTL to t=100 and moves it to MRU.
        cache.set("a".to_owned(), 10);
        cache.set("c".to_owned(), 3);

        // "b" should have been evicted rather than "a".
        assert_eq!(cache.get("b"), None);
        assert_eq!(cache.get("a"), Some(10));
        assert_eq!(cache.get("c"), Some(3));

        // At t=80 (40s after refresh), "a" and "c" are still valid.
        *now.lock() += Duration::from_secs(40);
        assert_eq!(cache.get("a"), Some(10));
        assert_eq!(cache.get("c"), Some(3));

        // At t=100 (60s after refresh), both expire.
        *now.lock() += Duration::from_secs(20);
        assert_eq!(cache.get("a"), None);
        assert_eq!(cache.get("c"), None);
        assert!(cache.is_empty());
    }

    #[test]
    fn zero_capacity_defaults_and_zero_ttl_disables_expiration() {
        let (now, clock) = test_clock();
        let cache: TtlLru<String, i32> = TtlLru::with_clock(0, Duration::ZERO, clock);

        assert_eq!(cache.capacity(), DEFAULT_LRU_MAX_ENTRIES);
        assert_eq!(cache.ttl(), Duration::ZERO);

        cache.set("forever".to_owned(), 42);
        *now.lock() += Duration::from_secs(86_400);
        assert_eq!(cache.get("forever"), Some(42));
    }

    #[test]
    fn delete_clear_len_and_is_empty() {
        let (now, clock) = test_clock();
        let cache: TtlLru<String, String> = TtlLru::with_clock(4, Duration::from_secs(30), clock);

        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);

        cache.set("k1".to_owned(), "v1".to_owned());
        cache.set("k2".to_owned(), "v2".to_owned());
        assert!(!cache.is_empty());
        assert_eq!(cache.len(), 2);

        assert_eq!(cache.delete("k1"), Some("v1".to_owned()));
        assert_eq!(cache.delete("k1"), None);
        assert_eq!(cache.len(), 1);

        // Deleting an expired key removes it and returns None.
        *now.lock() += Duration::from_secs(31);
        assert_eq!(cache.delete("k2"), None);
        assert!(cache.is_empty());

        cache.set("k3".to_owned(), "v3".to_owned());
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn concurrent_access_is_thread_safe() {
        let cache: Arc<TtlLru<usize, usize>> = Arc::new(TtlLru::new(64, Duration::from_secs(60)));
        let mut handles = Vec::new();

        for t in 0..8usize {
            let cache = Arc::clone(&cache);
            handles.push(thread::spawn(move || {
                for i in 0..500usize {
                    let key = (t * 31 + i) % 128;
                    cache.set(key, i);
                    let _ = cache.get(&key);
                    if i % 17 == 0 {
                        let _ = cache.delete(&key);
                    }
                    assert!(cache.len() <= 64);
                }
            }));
        }

        for h in handles {
            h.join().expect("worker thread panicked");
        }
        assert!(cache.len() <= 64);
        cache.clear();
        assert!(cache.is_empty());
    }
}
