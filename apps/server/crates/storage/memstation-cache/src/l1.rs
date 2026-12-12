use std::fmt;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use lru::LruCache;
use parking_lot::RwLock;

use crate::clock::Clock;

/// Default TTL used when a zero duration is supplied to [`L1Cache`] or [`crate::JsonStore`].
pub const DEFAULT_TTL: Duration = Duration::from_secs(120);

// Content-addressed keys may never be read again. Lazy TTL alone cannot bound them.
const MAX_ENTRIES: usize = 4096;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn normalize_ttl(ttl: Duration) -> Duration {
    if ttl.is_zero() { DEFAULT_TTL } else { ttl }
}

struct L1Entry {
    value: Vec<u8>,
    expires_at: Option<Instant>,
}

impl L1Entry {
    #[inline]
    fn is_expired(&self, now: Instant) -> bool {
        matches!(self.expires_at, Some(exp) if now >= exp)
    }
}

struct L1State {
    ttl: Duration,
    items: LruCache<String, L1Entry>,
    payload_bytes: usize,
}

impl L1State {
    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.items.pop(key) {
            self.payload_bytes -= key.len() + entry.value.len();
        }
    }

    fn clear(&mut self) {
        self.items.clear();
        self.payload_bytes = 0;
    }
}

/// Thread-safe in-process TTL cache storing raw byte payloads.
///
/// Entries are evicted in write order when the entry or byte limit is reached.
/// - Reads take a shared lock and defensively clone returned bytes.
/// - Expired entries are lazily removed on read.
/// - [`L1Cache::update_ttl`] updates the TTL and clears existing entries.
/// - [`L1Cache::delete_prefix`] with an empty prefix clears all entries.
pub struct L1Cache {
    state: RwLock<L1State>,
    clock: Clock,
}

impl L1Cache {
    /// Creates a new [`L1Cache`] with the given `ttl`.
    ///
    /// A zero `ttl` defaults to [`DEFAULT_TTL`] (2 minutes).
    pub fn new(ttl: Duration) -> Self {
        Self::with_clock(ttl, Clock::system())
    }

    pub(crate) fn with_clock(ttl: Duration, clock: Clock) -> Self {
        Self {
            state: RwLock::new(L1State {
                ttl: normalize_ttl(ttl),
                items: LruCache::new(NonZeroUsize::new(MAX_ENTRIES).unwrap()),
                payload_bytes: 0,
            }),
            clock,
        }
    }

    /// Returns the currently configured TTL.
    pub fn ttl(&self) -> Duration {
        self.state.read().ttl
    }

    /// Looks up `key`, returning a cloned payload if present and not expired.
    ///
    /// Expired entries are lazily evicted under a write lock (re-checking
    /// expiration to avoid racing with a concurrent [`Self::set`]).
    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let now = self.clock.now();
        {
            let state = self.state.read();
            match state.items.peek(key) {
                Some(entry) if !entry.is_expired(now) => return Some(entry.value.clone()),
                Some(_) => {}
                None => return None,
            }
        }

        let mut state = self.state.write();
        if let Some(entry) = state.items.peek(key)
            && entry.is_expired(now)
        {
            state.remove(key);
        }
        None
    }

    /// Inserts or replaces `key` with `value` using the cache's current TTL.
    pub fn set(&self, key: impl Into<String>, value: impl Into<Vec<u8>>) {
        let key = key.into();
        let value = value.into();
        let bytes = key.len().saturating_add(value.len());
        let mut state = self.state.write();
        state.remove(&key);
        if bytes > MAX_PAYLOAD_BYTES {
            return;
        }
        while state.items.len() >= MAX_ENTRIES || state.payload_bytes + bytes > MAX_PAYLOAD_BYTES {
            if let Some((old_key, old)) = state.items.pop_lru() {
                state.payload_bytes -= old_key.len() + old.value.len();
            } else {
                break;
            }
        }
        let expires_at = self.clock.now().checked_add(state.ttl);
        state.payload_bytes += bytes;
        state.items.put(key, L1Entry { value, expires_at });
    }

    /// Updates the cache TTL and clears all currently cached entries.
    ///
    /// A zero `ttl` defaults to [`DEFAULT_TTL`] (2 minutes).
    pub fn update_ttl(&self, ttl: Duration) {
        let ttl = normalize_ttl(ttl);
        let mut state = self.state.write();
        state.ttl = ttl;
        state.clear();
    }

    /// Removes a single key from the cache, if present.
    pub fn delete(&self, key: &str) {
        self.state.write().remove(key);
    }

    /// Removes all keys starting with `prefix`.
    ///
    /// Passing an empty `prefix` clears the entire cache.
    pub fn delete_prefix(&self, prefix: &str) {
        let mut state = self.state.write();
        if prefix.is_empty() {
            state.clear();
        } else {
            let keys: Vec<_> = state
                .items
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, _)| k.clone())
                .collect();
            for key in keys {
                state.remove(&key);
            }
        }
    }

    /// Removes all entries from the cache.
    pub fn clear(&self) {
        self.state.write().clear();
    }

    /// Returns the number of entries currently stored (including uncollected expired entries).
    pub fn len(&self) -> usize {
        self.state.read().items.len()
    }

    /// Returns `true` if no entries are currently stored.
    pub fn is_empty(&self) -> bool {
        self.state.read().items.is_empty()
    }
}

impl Default for L1Cache {
    fn default() -> Self {
        Self::new(DEFAULT_TTL)
    }
}

impl fmt::Debug for L1Cache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state.read();
        f.debug_struct("L1Cache")
            .field("ttl", &state.ttl)
            .field("len", &state.items.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use parking_lot::Mutex;

    use super::*;

    fn test_clock() -> (Arc<Mutex<Instant>>, Clock) {
        let now = Arc::new(Mutex::new(Instant::now()));
        let reader = Arc::clone(&now);
        let clock = Clock::mock(move || *reader.lock());
        (now, clock)
    }

    #[test]
    fn set_get_and_defensive_clone() {
        let cache = L1Cache::new(Duration::from_secs(60));
        assert!(cache.is_empty());
        assert_eq!(cache.get("missing"), None);

        cache.set("k1", b"hello".to_vec());
        assert_eq!(cache.len(), 1);
        assert!(!cache.is_empty());

        let mut got = cache.get("k1").expect("expected cache hit");
        assert_eq!(got, b"hello");

        // Mutating the returned buffer must not affect cached bytes.
        got[0] = b'X';
        assert_eq!(cache.get("k1").as_deref(), Some(b"hello".as_slice()));
    }

    #[test]
    fn ttl_expiration_and_lazy_cleanup() {
        let (now, clock) = test_clock();
        let cache = L1Cache::with_clock(Duration::from_secs(30), clock);

        cache.set("a", b"1".to_vec());
        cache.set("b", b"2".to_vec());

        *now.lock() += Duration::from_secs(29);
        assert_eq!(cache.get("a").as_deref(), Some(b"1".as_slice()));

        *now.lock() += Duration::from_secs(1);
        assert_eq!(cache.get("a"), None);
        // Expired entry "a" was lazily evicted, leaving only "b".
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get("b"), None);
        assert!(cache.is_empty());
    }

    #[test]
    fn zero_ttl_defaults_to_two_minutes_and_update_ttl_clears() {
        let (now, clock) = test_clock();
        let cache = L1Cache::with_clock(Duration::ZERO, clock);
        assert_eq!(cache.ttl(), DEFAULT_TTL);

        cache.set("k", b"v".to_vec());
        assert_eq!(cache.get("k").as_deref(), Some(b"v".as_slice()));

        cache.update_ttl(Duration::from_secs(10));
        assert_eq!(cache.ttl(), Duration::from_secs(10));
        assert!(cache.is_empty(), "update_ttl must clear existing entries");

        cache.set("k2", b"v2".to_vec());
        *now.lock() += Duration::from_secs(10);
        assert_eq!(cache.get("k2"), None);

        cache.update_ttl(Duration::ZERO);
        assert_eq!(cache.ttl(), DEFAULT_TTL);
    }

    #[test]
    fn delete_prefix_and_clear() {
        let cache = L1Cache::new(Duration::from_secs(60));
        cache.set("user:1:settings", b"s1".to_vec());
        cache.set("user:1:memories", b"m1".to_vec());
        cache.set("user:2:settings", b"s2".to_vec());

        cache.delete("user:1:settings");
        assert_eq!(cache.get("user:1:settings"), None);
        assert_eq!(
            cache.get("user:1:memories").as_deref(),
            Some(b"m1".as_slice())
        );

        cache.set("user:1:extra", b"e1".to_vec());
        cache.delete_prefix("user:1:");
        assert_eq!(cache.get("user:1:memories"), None);
        assert_eq!(cache.get("user:1:extra"), None);
        assert_eq!(
            cache.get("user:2:settings").as_deref(),
            Some(b"s2".as_slice())
        );

        // Empty prefix clears everything.
        cache.delete_prefix("");
        assert!(cache.is_empty());

        cache.set("x", b"y".to_vec());
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn one_shot_keys_are_bounded_and_replacements_release_payload_bytes() {
        let cache = L1Cache::default();
        for n in 0..=MAX_ENTRIES {
            cache.set(format!("key:{n}"), vec![0; 10]);
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        assert!(cache.get("key:0").is_none());
        cache.set("key:1", vec![0; 100]);
        cache.delete_prefix("key:");
        assert_eq!(cache.state.read().payload_bytes, 0);
        cache.set("key", vec![1]);
        assert_eq!(cache.state.read().payload_bytes, 4);
        cache.clear();
        assert_eq!(cache.state.read().payload_bytes, 0);
    }

    #[test]
    fn concurrent_access_is_thread_safe() {
        let cache = Arc::new(L1Cache::new(Duration::from_secs(60)));
        let mut handles = Vec::new();

        for t in 0..8 {
            let cache = Arc::clone(&cache);
            handles.push(thread::spawn(move || {
                for i in 0..200 {
                    let key = format!("ns:{t}:k:{i}");
                    cache.set(key.clone(), format!("val:{t}:{i}").into_bytes());
                    let _ = cache.get(&key);
                    if i % 10 == 0 {
                        cache.delete(&key);
                    }
                    if i % 50 == 0 {
                        cache.delete_prefix(&format!("ns:{t}:k:1"));
                    }
                }
            }));
        }

        for h in handles {
            h.join().expect("worker thread panicked");
        }
        cache.clear();
        assert!(cache.is_empty());
    }
}
