//! Thread-safe in-memory and two-level (L1 + Redis L2) caching primitives for MemStation.
//!
//! - [`L1Cache`]: In-process TTL byte cache with prefix invalidation and live TTL updates.
//! - [`TtlLru`]: Generic bounded LRU cache with per-entry TTL backed by `parking_lot::Mutex<lru::LruCache>`.
//! - [`JsonStore`]: Two-level L1 + Redis L2 typed JSON cache with Redis Pub/Sub cross-instance
//!   L1 invalidation and graceful degradation to L1 on transient Redis failures.

mod clock;
mod json_store;
mod l1;
mod lru;

pub use json_store::{INVALIDATION_CHANNEL, InvalidationHandle, JsonStore};
pub use l1::{DEFAULT_TTL, L1Cache};
pub use lru::{DEFAULT_LRU_MAX_ENTRIES, TtlLru};
