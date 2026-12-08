//! Thread-safe bounded caches (TokenIDCache, delta-only QueryPrefixKVCache) and
//! globally optimal 1D DP sequence batching / attention length bucketing utilities.

use lru::LruCache;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufReader, BufWriter, Read, Write};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokenizers::Tokenizer;

const TOKEN_CACHE_MAGIC: &[u8; 5] = b"MSTK\x02";
static TOKEN_CACHE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const PAD_ALIGN_TOKENS: usize = 8;
pub const ATTN_PAD_ALIGN_TOKENS: usize = 4;
pub const DEFAULT_PASS_COST_TOKENS: usize = 150;
pub const ATTN_BUCKET_PASS_COST_TOKENS: usize = 600;
pub const PACK_MAX_TOKENS: usize = 4096;
pub const QUERY_PREFIX_LRU_MAX: usize = 128;
pub const QUERY_PREFIX_LRU_MAX_BYTES: usize = 256 * 1024 * 1024;
pub const DOC_TOKEN_LRU_MAX: usize = 8192;

/// Thread-safe bounded LRU cache mapping raw text -> token IDs.
/// Shared across co-resident reranker engines with identical tokenizer fingerprint.
pub struct TokenIDCache {
    max_entries: usize,
    inner: Mutex<LruCache<String, Arc<Vec<u32>>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    dirty_inserts: AtomicUsize,
    flushing: AtomicBool,
    last_flushed: Mutex<Instant>,
}

struct FlushResetGuard<'a>(&'a AtomicBool);

impl Drop for FlushResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl TokenIDCache {
    pub fn new(max_entries: usize) -> Self {
        let cap = max_entries.max(64);
        Self {
            max_entries: cap,
            inner: Mutex::new(LruCache::new(NonZeroUsize::new(cap).unwrap())),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            dirty_inserts: AtomicUsize::new(0),
            flushing: AtomicBool::new(false),
            last_flushed: Mutex::new(Instant::now()),
        }
    }

    pub fn get(&self, key: &str) -> Option<Arc<Vec<u32>>> {
        let mut guard = self.inner.lock();
        if let Some(v) = guard.get(key).cloned() {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(v)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    pub fn put_many(&self, pairs: Vec<(String, Arc<Vec<u32>>)>) {
        if pairs.is_empty() {
            return;
        }
        let added = pairs.len();
        let mut guard = self.inner.lock();
        for (key, val) in pairs {
            guard.put(key, val);
        }
        self.dirty_inserts.fetch_add(added, Ordering::Relaxed);
    }

    pub fn clear(&self) {
        self.inner.lock().clear();
        self.dirty_inserts.store(0, Ordering::Relaxed);
    }

    pub fn len(&self) -> usize {
        self.inner.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.max_entries
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    pub fn dirty_inserts(&self) -> usize {
        self.dirty_inserts.load(Ordering::Relaxed)
    }

    /// Returns true when enough new entries accumulated since the last flush AND
    /// at least `min_interval` has elapsed, avoiding frequent hot-path disk writes.
    pub fn should_flush(&self, min_dirty: usize, min_interval: Duration) -> bool {
        if self.flushing.load(Ordering::Acquire) {
            return false;
        }
        if self.dirty_inserts.load(Ordering::Relaxed) < min_dirty {
            return false;
        }
        self.last_flushed.lock().elapsed() >= min_interval
    }

    /// Atomically claim the periodic background flush slot if `should_flush` holds.
    /// Prevents concurrent background flush thundering herds and out-of-order renames.
    pub fn try_claim_flush(&self, min_dirty: usize, min_interval: Duration) -> bool {
        if self.dirty_inserts.load(Ordering::Relaxed) < min_dirty {
            return false;
        }
        if self.last_flushed.lock().elapsed() < min_interval {
            return false;
        }
        self.flushing
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Release a flush slot previously claimed via [`try_claim_flush`] (used on skipped/aborted flush).
    pub fn release_flush_claim(&self) {
        self.flushing.store(false, Ordering::Release);
    }

    /// Persist all cached `(text -> token_ids)` entries to a compact versioned binary file
    /// keyed by `fingerprint` with SHA-256 integrity verification.
    /// Writes atomically via a sibling temporary file + `sync_all` + rename.
    pub fn save_to_file(&self, path: &Path, fingerprint: &str) -> std::io::Result<usize> {
        let _flush_guard = FlushResetGuard(&self.flushing);
        let (snapshot, dirty_before) = {
            let guard = self.inner.lock();
            let dirty = self.dirty_inserts.load(Ordering::Relaxed);
            // Iterate oldest -> newest so loading restores recency order.
            let entries: Vec<(String, Arc<Vec<u32>>)> = guard
                .iter()
                .rev()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (entries, dirty)
        };

        let mut payload = Vec::new();
        let fp_bytes = fingerprint.as_bytes();
        payload.extend_from_slice(&(fp_bytes.len() as u32).to_le_bytes());
        payload.extend_from_slice(fp_bytes);
        payload.extend_from_slice(&(snapshot.len() as u32).to_le_bytes());
        for (text, ids) in &snapshot {
            let tb = text.as_bytes();
            payload.extend_from_slice(&(tb.len() as u32).to_le_bytes());
            payload.extend_from_slice(tb);
            payload.extend_from_slice(&(ids.len() as u32).to_le_bytes());
            for &id in ids.iter() {
                payload.extend_from_slice(&id.to_le_bytes());
            }
        }
        let digest: [u8; 32] = Sha256::digest(&payload).into();

        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let seq = TOKEN_CACHE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_extension(format!("tmp.{}.{}", std::process::id(), seq));
        let write_res = (|| -> std::io::Result<()> {
            let file = fs::File::create(&tmp_path)?;
            let mut w = BufWriter::new(file);
            w.write_all(TOKEN_CACHE_MAGIC)?;
            w.write_all(&digest)?;
            w.write_all(&payload)?;
            w.flush()?;
            w.get_ref().sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        let _ = self
            .dirty_inserts
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                Some(cur.saturating_sub(dirty_before))
            });
        *self.last_flushed.lock() = Instant::now();
        Ok(snapshot.len())
    }

    /// Restore cached `(text -> token_ids)` entries from a persisted snapshot if the
    /// binary magic, SHA-256 digest, and `expected_fingerprint` match.
    /// Corrupt, truncated, or mismatched files are cleanly ignored (returns `Ok(0)`).
    pub fn load_from_file(
        &self,
        path: &Path,
        expected_fingerprint: &str,
    ) -> std::io::Result<usize> {
        if !path.is_file() {
            return Ok(0);
        }
        let file = fs::File::open(path)?;
        let mut r = BufReader::new(file);
        let mut magic = [0u8; 5];
        if r.read_exact(&mut magic).is_err() || &magic != TOKEN_CACHE_MAGIC {
            return Ok(0);
        }
        let mut expected_digest = [0u8; 32];
        if r.read_exact(&mut expected_digest).is_err() {
            return Ok(0);
        }
        let mut payload = Vec::new();
        if r.read_to_end(&mut payload).is_err() {
            return Ok(0);
        }
        let actual_digest: [u8; 32] = Sha256::digest(&payload).into();
        if actual_digest != expected_digest {
            return Ok(0);
        }

        let mut cur = payload.as_slice();
        let Some(fp_len) = read_u32_le(&mut cur) else {
            return Ok(0);
        };
        if fp_len > 1024 || cur.len() < fp_len as usize {
            return Ok(0);
        }
        let (fp_buf, rest) = cur.split_at(fp_len as usize);
        cur = rest;
        if fp_buf != expected_fingerprint.as_bytes() {
            return Ok(0);
        }
        let Some(count) = read_u32_le(&mut cur) else {
            return Ok(0);
        };
        let to_read = (count as usize).min(self.max_entries);
        let mut pairs = Vec::with_capacity(to_read);
        for _ in 0..count {
            let Some(text_len) = read_u32_le(&mut cur) else {
                return Ok(0);
            };
            if text_len > 2 * 1024 * 1024 || cur.len() < text_len as usize {
                return Ok(0);
            }
            let (text_buf, rest) = cur.split_at(text_len as usize);
            cur = rest;
            let Ok(text) = std::str::from_utf8(text_buf) else {
                return Ok(0);
            };
            let Some(id_len) = read_u32_le(&mut cur) else {
                return Ok(0);
            };
            if id_len > 262_144 || cur.len() < (id_len as usize) * 4 {
                return Ok(0);
            }
            let (id_bytes, rest) = cur.split_at((id_len as usize) * 4);
            cur = rest;
            let ids: Vec<u32> = id_bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect();
            pairs.push((text.to_string(), Arc::new(ids)));
        }
        if !cur.is_empty() {
            return Ok(0);
        }
        // Retain only the newest `max_entries` entries (snapshot is oldest -> newest).
        let start = pairs.len().saturating_sub(self.max_entries);
        let loaded = pairs.len() - start;
        {
            let mut guard = self.inner.lock();
            for (key, val) in pairs.into_iter().skip(start) {
                guard.put(key, val);
            }
        }
        self.dirty_inserts.store(0, Ordering::Relaxed);
        *self.last_flushed.lock() = Instant::now();
        Ok(loaded)
    }
}

fn read_u32_le(r: &mut impl Read) -> Option<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

/// Deterministic tokenizer fingerprint so co-resident models sharing identical BPE
/// vocabulary and special token IDs share one `TokenIDCache`.
pub fn tokenizer_fingerprint(
    tokenizer: &Tokenizer,
    pad_id: Option<u32>,
    eos_id: Option<u32>,
    bos_id: Option<u32>,
) -> String {
    const PROBES: &[&str] = &[
        "Hello, world! MemStation 2026.",
        " document passage with leading space",
        "中文检索与长期记忆测试",
        "<|im_start|>user\n<Query>: test\n<Document>: passage<|im_end|>",
    ];
    let mut hasher = Sha256::new();
    let header = format!("pad={pad_id:?};eos={eos_id:?};bos={bos_id:?};");
    hasher.update(header.as_bytes());
    for probe in PROBES {
        if let Ok(enc) = tokenizer.encode(*probe, false) {
            for (i, id) in enc.get_ids().iter().enumerate() {
                if i > 0 {
                    hasher.update(b",");
                }
                hasher.update(id.to_string().as_bytes());
            }
        }
        hasher.update(b"|");
    }
    let digest = hex::encode(hasher.finalize());
    digest[..24].to_string()
}

/// Trait implemented by cached delta `q_tail` KV entries so `QueryPrefixKVCache`
/// can enforce strict byte budgets without duplicating `static_kv`.
pub trait ByteSized {
    fn byte_size(&self) -> usize;
}

/// Thread-safe LRU cache for delta query-prefix (`q_tail`) KV buffers bounded by
/// BOTH entry count (`max_entries`, default 128) and byte budget (`max_bytes`, default 256 MB).
///
/// Stores ONLY the delta `q_tail` KV per query — never duplicating `static_kv`.
pub struct QueryPrefixKVCache<V: ByteSized> {
    max_entries: usize,
    max_bytes: usize,
    inner: Mutex<QueryPrefixCacheState<V>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

struct QueryPrefixCacheState<V: ByteSized> {
    entries: LruCache<String, Arc<V>>,
    total_bytes: usize,
}

impl<V: ByteSized> QueryPrefixKVCache<V> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        let cap = max_entries.max(1);
        let budget = max_bytes.max(1024);
        Self {
            max_entries: cap,
            max_bytes: budget,
            inner: Mutex::new(QueryPrefixCacheState {
                entries: LruCache::unbounded(),
                total_bytes: 0,
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.inner.lock().entries.contains(key)
    }

    pub fn get(&self, key: &str) -> Option<Arc<V>> {
        if let Some(v) = self.inner.lock().entries.get(key).cloned() {
            self.hits.fetch_add(1, Ordering::Relaxed);
            Some(v)
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            None
        }
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    pub fn put(&self, key: String, value: Arc<V>) {
        let size = value.byte_size();
        let mut state = self.inner.lock();
        if let Some(old) = state.entries.pop(&key) {
            state.total_bytes = state.total_bytes.saturating_sub(old.byte_size());
        }
        state.entries.put(key, value);
        state.total_bytes = state.total_bytes.saturating_add(size);

        while state.entries.len() > self.max_entries
            || (state.entries.len() > 1 && state.total_bytes > self.max_bytes)
        {
            if let Some((_, evicted)) = state.entries.pop_lru() {
                state.total_bytes = state.total_bytes.saturating_sub(evicted.byte_size());
            } else {
                break;
            }
        }
    }

    pub fn clear(&self) {
        let mut state = self.inner.lock();
        state.entries.clear();
        state.total_bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn total_bytes(&self) -> usize {
        self.inner.lock().total_bytes
    }
}

/// Sort sequences by length and pack into token-budgeted chunks with 0% Linear/MLP padding.
pub fn pack_token_chunks<T: Clone>(
    indexed_seqs: &[(usize, Vec<T>)],
    pack_limit: usize,
) -> Vec<Vec<(usize, Vec<T>)>> {
    let mut ordered: Vec<(usize, Vec<T>)> = indexed_seqs.to_vec();
    ordered.sort_by_key(|item| item.1.len());
    let limit = pack_limit.max(1);

    let mut chunks: Vec<Vec<(usize, Vec<T>)>> = Vec::new();
    let mut cur_chunk: Vec<(usize, Vec<T>)> = Vec::new();
    let mut cur_toks: usize = 0;

    for item in ordered {
        let slen = item.1.len();
        if !cur_chunk.is_empty() && cur_toks + slen > limit {
            chunks.push(cur_chunk);
            cur_chunk = Vec::new();
            cur_toks = 0;
        }
        cur_toks += slen;
        cur_chunk.push(item);
    }
    if !cur_chunk.is_empty() {
        chunks.push(cur_chunk);
    }
    chunks
}

/// Globally optimal 1D DP partitioning over sorted sequence lengths.
pub fn build_dp_batches<T: Clone>(
    indexed_seqs: &[(usize, Vec<T>)],
    max_batch_docs: usize,
    max_batch_tokens: usize,
    pass_cost_tokens: usize,
) -> Vec<Vec<(usize, Vec<T>)>> {
    let mut ordered: Vec<(usize, Vec<T>)> = indexed_seqs.to_vec();
    ordered.sort_by_key(|item| item.1.len());
    dp_partition(
        &ordered,
        max_batch_docs.max(1),
        max_batch_tokens.max(256),
        pass_cost_tokens,
        PAD_ALIGN_TOKENS,
    )
}

/// DP length bucketing for Attention-only padding inside a packed token chunk.
/// Expects `ordered_seqs` already sorted by ascending length.
pub fn build_attn_buckets<T: Clone>(
    ordered_seqs: &[(usize, Vec<T>)],
    attn_pass_cost: usize,
    max_bucket_docs: usize,
    max_bucket_tokens: usize,
) -> Vec<Vec<(usize, Vec<T>)>> {
    dp_partition(
        ordered_seqs,
        max_bucket_docs.max(1),
        max_bucket_tokens.max(256),
        attn_pass_cost,
        ATTN_PAD_ALIGN_TOKENS,
    )
}

fn dp_partition<T: Clone>(
    ordered: &[(usize, Vec<T>)],
    max_docs: usize,
    max_tokens: usize,
    pass_cost: usize,
    pad_align: usize,
) -> Vec<Vec<(usize, Vec<T>)>> {
    let n = ordered.len();
    if n == 0 {
        return Vec::new();
    }
    let lens: Vec<usize> = ordered.iter().map(|item| item.1.len()).collect();
    let mut dp = vec![f64::INFINITY; n + 1];
    let mut prev = vec![0usize; n + 1];
    dp[0] = 0.0;

    for j in 1..=n {
        let aligned_max = lens[j - 1].div_ceil(pad_align) * pad_align;
        let start_min = j.saturating_sub(max_docs);
        for i in (start_min..j).rev() {
            let cnt = j - i;
            let area = cnt * aligned_max;
            if cnt > 1 && area > max_tokens {
                break;
            }
            let cost = dp[i] + (pass_cost as f64) + (area as f64);
            if cost < dp[j] {
                dp[j] = cost;
                prev[j] = i;
            }
        }
    }

    let mut batches = Vec::new();
    let mut cur = n;
    while cur > 0 {
        let i = prev[cur];
        batches.push(ordered[i..cur].to_vec());
        cur = i;
    }
    batches.reverse();
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_id_cache_sha256_integrity_rejects_tampered_snapshot() {
        let dir =
            std::env::temp_dir().join(format!("memstation-tok-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tokens.mstk");

        let cache = TokenIDCache::new(16);
        cache.put_many(vec![
            ("hello".into(), Arc::new(vec![1, 2, 3])),
            ("world".into(), Arc::new(vec![4, 5])),
        ]);
        assert_eq!(cache.save_to_file(&path, "fp-v1").unwrap(), 2);

        // Clean reload restores both entries.
        let reloaded = TokenIDCache::new(16);
        assert_eq!(reloaded.load_from_file(&path, "fp-v1").unwrap(), 2);
        assert_eq!(reloaded.get("hello").as_deref(), Some(&vec![1, 2, 3]));
        assert_eq!(reloaded.get("world").as_deref(), Some(&vec![4, 5]));

        // Flip 1 byte in the payload -> SHA-256 verification must reject cleanly (returns 0).
        let mut bytes = fs::read(&path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(&path, &bytes).unwrap();

        let tampered = TokenIDCache::new(16);
        assert_eq!(tampered.load_from_file(&path, "fp-v1").unwrap(), 0);
        assert!(tampered.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
