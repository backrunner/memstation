use std::fmt;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use futures::StreamExt;
use parking_lot::RwLock;
use redis::AsyncCommands;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use uuid::Uuid;

use crate::l1::{L1Cache, normalize_ttl};

/// Redis Pub/Sub channel used to broadcast cross-instance L1 cache invalidations.
pub const INVALIDATION_CHANNEL: &str = "memstation:cache:invalidate";

const PUBSUB_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const PUBSUB_INITIAL_BACKOFF: Duration = Duration::from_millis(100);
const PUBSUB_MAX_BACKOFF: Duration = Duration::from_secs(5);
const REDIS_SCAN_COUNT: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct InvalidationEvent {
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
}

struct RedisState {
    client: redis::Client,
    conn_manager: RwLock<Option<redis::aio::ConnectionManager>>,
    connect_lock: tokio::sync::Mutex<()>,
}

struct ListenerHandleInner {
    shutdown_tx: watch::Sender<bool>,
    join_handle: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct JsonStoreInner {
    id: String,
    l1: Arc<L1Cache>,
    ttl: RwLock<Duration>,
    redis: Option<RedisState>,
    listener: tokio::sync::Mutex<Option<Arc<ListenerHandleInner>>>,
}

impl Drop for JsonStoreInner {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.listener.try_lock()
            && let Some(listener) = guard.take()
        {
            let _ = listener.shutdown_tx.send(true);
        }
    }
}

/// Handle returned by [`JsonStore::start_invalidation_listener`].
///
/// Dropping this handle does **not** stop the background listener; the listener
/// remains active until [`InvalidationHandle::shutdown`], [`JsonStore::close`],
/// or the last clone of the owning [`JsonStore`] is dropped.
#[derive(Clone)]
pub struct InvalidationHandle {
    inner: Option<Arc<ListenerHandleInner>>,
}

impl InvalidationHandle {
    /// Returns `true` if a background Redis Pub/Sub invalidation listener was started.
    pub fn is_active(&self) -> bool {
        self.inner.is_some()
    }

    /// Signals the background listener to stop and waits for it to terminate.
    pub async fn shutdown(&self) {
        if let Some(inner) = &self.inner {
            let _ = inner.shutdown_tx.send(true);
            let handle = inner.join_handle.lock().await.take();
            if let Some(handle) = handle {
                let _ = handle.await;
            }
        }
    }
}

impl fmt::Debug for InvalidationHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InvalidationHandle")
            .field("active", &self.is_active())
            .finish()
    }
}

/// Two-level L1 (in-process) + L2 (optional Redis) typed JSON cache with
/// cross-instance Redis Pub/Sub L1 invalidation.
///
/// Mirrors Go's `cache.JSONStore`, with graceful degradation to L1 whenever
/// Redis is unconfigured (`None`) or encounters transient I/O errors:
/// - `get_json<T>`: checks L1 first; on miss, queries Redis L2 and populates L1.
/// - `set_json<T>`: serializes JSON, writes L1, then best-effort writes L2 and
///   publishes a key invalidation event.
/// - `delete` / `delete_prefix`: invalidates L1 immediately, then best-effort
///   deletes from L2 and publishes an invalidation event.
/// - `start_invalidation_listener`: subscribes to [`INVALIDATION_CHANNEL`] and
///   invalidates local L1 entries for events emitted by other instances.
#[derive(Clone)]
pub struct JsonStore {
    inner: Arc<JsonStoreInner>,
}

impl JsonStore {
    /// Constructs a new [`JsonStore`].
    ///
    /// - Passing `redis_client = None` runs in L1-only mode.
    /// - Passing `ttl = Duration::ZERO` defaults to [`crate::DEFAULT_TTL`] (2 minutes).
    pub fn new(redis_client: Option<redis::Client>, ttl: Duration) -> Self {
        let ttl = normalize_ttl(ttl);
        let redis = redis_client.map(|client| RedisState {
            client,
            conn_manager: RwLock::new(None),
            connect_lock: tokio::sync::Mutex::new(()),
        });
        Self {
            inner: Arc::new(JsonStoreInner {
                id: Uuid::new_v4().to_string(),
                l1: Arc::new(L1Cache::new(ttl)),
                ttl: RwLock::new(ttl),
                redis,
                listener: tokio::sync::Mutex::new(None),
            }),
        }
    }

    /// Convenience constructor for L1-only mode (no Redis L2 backend).
    pub fn in_memory(ttl: Duration) -> Self {
        Self::new(None, ttl)
    }

    /// Constructs a [`JsonStore`] from an optional Redis URL string.
    ///
    /// If `redis_url` is `None` or blank, returns an L1-only store.
    pub fn from_redis_url(redis_url: Option<&str>, ttl: Duration) -> anyhow::Result<Self> {
        let client = match redis_url.map(str::trim).filter(|url| !url.is_empty()) {
            Some(url) => Some(redis::Client::open(url)?),
            None => None,
        };
        Ok(Self::new(client, ttl))
    }

    /// Returns `true` if a Redis L2 backend is configured.
    pub fn is_redis_enabled(&self) -> bool {
        self.inner.redis.is_some()
    }

    /// Returns this store instance's unique identifier (used to ignore self-published invalidations).
    pub fn instance_id(&self) -> &str {
        &self.inner.id
    }

    /// Returns the currently configured cache TTL.
    pub fn ttl(&self) -> Duration {
        *self.inner.ttl.read()
    }

    /// Updates the TTL for both L1 and future L2 writes, clearing L1 entries.
    ///
    /// A zero `ttl` defaults to [`crate::DEFAULT_TTL`] (2 minutes).
    pub fn update_ttl(&self, ttl: Duration) {
        let ttl = normalize_ttl(ttl);
        *self.inner.ttl.write() = ttl;
        self.inner.l1.update_ttl(ttl);
    }

    /// Clears only the local L1 cache.
    pub fn clear_l1(&self) {
        self.inner.l1.clear();
    }

    /// Fetches and deserializes a typed JSON value by `key`.
    ///
    /// Checks L1 first; on miss, falls through to Redis L2 (when enabled) and
    /// warms L1 on hit. Transient Redis errors are logged and degrade to a miss
    /// (`Ok(None)`), while JSON deserialization failures return `Err`.
    pub async fn get_json<T>(&self, key: &str) -> anyhow::Result<Option<T>>
    where
        T: DeserializeOwned,
    {
        if let Some(raw) = self.inner.l1.get(key) {
            let value = serde_json::from_slice::<T>(&raw)?;
            return Ok(Some(value));
        }

        let Some(mut conn) = self.try_redis_conn("get").await else {
            return Ok(None);
        };

        let payload: Option<Vec<u8>> = match conn.get(key).await {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(
                    key,
                    error = %err,
                    "redis cache get failed; degrading to L1"
                );
                return Ok(None);
            }
        };

        let Some(bytes) = payload else {
            return Ok(None);
        };

        let value = serde_json::from_slice::<T>(&bytes)?;
        self.inner.l1.set(key, bytes);
        Ok(Some(value))
    }

    /// Batch-fetches and deserializes typed JSON values for `keys`.
    ///
    /// Checks L1 for each key first, then fetches ALL remaining misses from Redis L2
    /// in a single `MGET` round-trip (degrading gracefully to L1 on Redis failure)
    /// and warms L1 for every valid hit. Malformed entries are skipped rather than
    /// aborting the whole batch.
    pub async fn get_many_json<T>(&self, keys: &[String]) -> Vec<Option<T>>
    where
        T: DeserializeOwned,
    {
        if keys.is_empty() {
            return Vec::new();
        }
        let mut results: Vec<Option<T>> = (0..keys.len()).map(|_| None).collect();
        let mut miss_indices: Vec<usize> = Vec::new();
        let mut miss_keys: Vec<&str> = Vec::new();

        for (idx, key) in keys.iter().enumerate() {
            if let Some(raw) = self.inner.l1.get(key)
                && let Ok(val) = serde_json::from_slice::<T>(&raw)
            {
                results[idx] = Some(val);
                continue;
            }
            miss_indices.push(idx);
            miss_keys.push(key.as_str());
        }

        if miss_keys.is_empty() {
            return results;
        }

        let Some(mut conn) = self.try_redis_conn("mget").await else {
            return results;
        };

        let payloads: Vec<Option<Vec<u8>>> = match redis::cmd("MGET")
            .arg(&miss_keys)
            .query_async(&mut conn)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(
                    count = miss_keys.len(),
                    error = %err,
                    "redis cache mget failed; degrading to L1"
                );
                return results;
            }
        };

        for ((idx, key), maybe_bytes) in miss_indices.into_iter().zip(miss_keys).zip(payloads) {
            if let Some(bytes) = maybe_bytes
                && let Ok(val) = serde_json::from_slice::<T>(&bytes)
            {
                self.inner.l1.set(key, bytes);
                results[idx] = Some(val);
            }
        }

        results
    }

    /// Batch-fetches typed JSON values directly from Redis L2 via a single `MGET`
    /// without reading or mutating `JsonStore`'s unbounded L1 map.
    ///
    /// Intended for services (e.g. `RerankService`, `EmbeddingService`) that maintain
    /// their own bounded `TtlLru` L1 cache and only need Redis as a shared L2 tier.
    pub async fn get_many_redis_json<T>(&self, keys: &[String]) -> Vec<Option<T>>
    where
        T: DeserializeOwned,
    {
        if keys.is_empty() {
            return Vec::new();
        }
        let mut results: Vec<Option<T>> = (0..keys.len()).map(|_| None).collect();
        let Some(mut conn) = self.try_redis_conn("mget_l2_only").await else {
            return results;
        };
        let key_refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let payloads: Vec<Option<Vec<u8>>> = match redis::cmd("MGET")
            .arg(&key_refs)
            .query_async(&mut conn)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!(
                    count = key_refs.len(),
                    error = %err,
                    "redis L2-only batch mget failed"
                );
                return results;
            }
        };
        for (idx, maybe_bytes) in payloads.into_iter().enumerate() {
            if let Some(bytes) = maybe_bytes
                && let Ok(val) = serde_json::from_slice::<T>(&bytes)
                && idx < results.len()
            {
                results[idx] = Some(val);
            }
        }
        results
    }

    /// Batch-serializes `(key, value)` pairs and writes them directly to Redis L2 in a
    /// single pipelined round-trip without duplicating entries into `JsonStore`'s L1 map.
    pub async fn set_many_redis_json<T>(&self, entries: &[(String, T)]) -> anyhow::Result<()>
    where
        T: Serialize,
    {
        if entries.is_empty() {
            return Ok(());
        }
        let Some(mut conn) = self.try_redis_conn("mset_l2_only").await else {
            return Ok(());
        };
        let mut serialized: Vec<(&str, Vec<u8>)> = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let payload = serde_json::to_vec(value)?;
            serialized.push((key.as_str(), payload));
        }
        let ttl_ms = self.ttl().as_millis().max(1) as u64;
        let mut pipe = redis::pipe();
        for (key, payload) in &serialized {
            pipe.cmd("SET")
                .arg(*key)
                .arg(payload.as_slice())
                .arg("PX")
                .arg(ttl_ms)
                .ignore();
        }
        if let Err(err) = pipe.query_async::<()>(&mut conn).await {
            tracing::warn!(
                count = serialized.len(),
                error = %err,
                "redis L2-only batch set failed"
            );
        }
        Ok(())
    }

    /// Batch-serializes `(key, value)` pairs and writes them to L1 and (best-effort)
    /// Redis L2 in a single pipelined round-trip with configured TTL.
    ///
    /// Intended for immutable content-addressed entries (such as rerank scores or
    /// embeddings keyed by model + content SHA-256), where cross-instance invalidation
    /// broadcasts are unnecessary.
    pub async fn set_many_json<T>(&self, entries: &[(String, T)]) -> anyhow::Result<()>
    where
        T: Serialize,
    {
        if entries.is_empty() {
            return Ok(());
        }
        // Serialize all entries before mutating L1 so a serialization error never leaves partial state.
        let mut serialized: Vec<(&str, Vec<u8>)> = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            let payload = serde_json::to_vec(value)?;
            serialized.push((key.as_str(), payload));
        }
        for (key, payload) in &serialized {
            self.inner.l1.set(*key, payload.clone());
        }

        let Some(mut conn) = self.try_redis_conn("mset_pipeline").await else {
            return Ok(());
        };

        let ttl_ms = self.ttl().as_millis().max(1) as u64;
        let mut pipe = redis::pipe();
        for (key, payload) in &serialized {
            pipe.cmd("SET")
                .arg(*key)
                .arg(payload.as_slice())
                .arg("PX")
                .arg(ttl_ms)
                .ignore();
        }
        if let Err(err) = pipe.query_async::<()>(&mut conn).await {
            tracing::warn!(
                count = serialized.len(),
                error = %err,
                "redis cache batch set failed; retaining values in L1"
            );
        }

        Ok(())
    }

    /// Serializes `value` as JSON and writes it to L1 and (best-effort) Redis L2,
    /// then broadcasts a cross-instance invalidation event.
    ///
    /// JSON serialization failures return `Err`. Transient Redis errors are logged
    /// while preserving the L1 write.
    pub async fn set_json<T>(&self, key: &str, value: &T) -> anyhow::Result<()>
    where
        T: Serialize + ?Sized,
    {
        let payload = serde_json::to_vec(value)?;
        self.inner.l1.set(key, payload.clone());

        let Some(mut conn) = self.try_redis_conn("set").await else {
            return Ok(());
        };

        let ttl_ms = self.ttl().as_millis().max(1) as u64;
        if let Err(err) = redis::cmd("SET")
            .arg(key)
            .arg(payload.as_slice())
            .arg("PX")
            .arg(ttl_ms)
            .query_async::<()>(&mut conn)
            .await
        {
            tracing::warn!(
                key,
                error = %err,
                "redis cache set failed; retaining value in L1"
            );
            return Ok(());
        }

        self.publish_invalidation(
            &mut conn,
            InvalidationEvent {
                source: self.inner.id.clone(),
                key: Some(key.to_owned()),
                prefix: None,
            },
        )
        .await;

        Ok(())
    }

    /// Deletes `key` from L1 and (best-effort) Redis L2, broadcasting a key
    /// invalidation event to peer instances.
    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        self.inner.l1.delete(key);

        let Some(mut conn) = self.try_redis_conn("delete").await else {
            return Ok(());
        };

        if let Err(err) = conn.del::<_, usize>(key).await {
            tracing::warn!(
                key,
                error = %err,
                "redis cache delete failed; L1 entry already evicted"
            );
            return Ok(());
        }

        self.publish_invalidation(
            &mut conn,
            InvalidationEvent {
                source: self.inner.id.clone(),
                key: Some(key.to_owned()),
                prefix: None,
            },
        )
        .await;

        Ok(())
    }

    /// Deletes all keys matching `prefix` from L1 and (best-effort) Redis L2 via
    /// `SCAN` + `DEL`, then broadcasts a prefix invalidation event to peer instances.
    pub async fn delete_prefix(&self, prefix: &str) -> anyhow::Result<()> {
        self.inner.l1.delete_prefix(prefix);

        let Some(mut conn) = self.try_redis_conn("delete_prefix").await else {
            return Ok(());
        };

        if let Err(err) = delete_redis_prefix(&mut conn, prefix).await {
            tracing::warn!(
                prefix,
                error = %err,
                "redis cache delete_prefix failed; L1 entries already evicted"
            );
            return Ok(());
        }

        self.publish_invalidation(
            &mut conn,
            InvalidationEvent {
                source: self.inner.id.clone(),
                key: None,
                prefix: Some(prefix.to_owned()),
            },
        )
        .await;

        Ok(())
    }

    /// Starts the background Redis Pub/Sub listener that evicts local L1 entries
    /// when peer instances publish key or prefix invalidations.
    ///
    /// - In L1-only mode (`redis_client == None`), returns an inactive handle immediately.
    /// - When Redis is reachable, confirms `SUBSCRIBE` before returning so subsequent
    ///   cross-instance writes are observed without startup races.
    /// - When Redis is transiently unreachable, logs a warning and retries in the
    ///   background with bounded exponential backoff.
    /// - Idempotent: calling again while a listener is already active returns a handle
    ///   to the existing listener.
    pub async fn start_invalidation_listener(&self) -> InvalidationHandle {
        let Some(redis_state) = &self.inner.redis else {
            return InvalidationHandle { inner: None };
        };

        let mut slot = self.inner.listener.lock().await;
        if let Some(existing) = slot.as_ref()
            && !*existing.shutdown_tx.borrow()
        {
            return InvalidationHandle {
                inner: Some(Arc::clone(existing)),
            };
        }

        let initial_pubsub = match connect_and_subscribe(&redis_state.client).await {
            Ok(pubsub) => Some(pubsub),
            Err(err) => {
                tracing::warn!(
                    channel = INVALIDATION_CHANNEL,
                    error = %err,
                    "initial redis pub/sub subscribe failed; retrying in background"
                );
                None
            }
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let client = redis_state.client.clone();
        let l1_weak = Arc::downgrade(&self.inner.l1);
        let source_id = self.inner.id.clone();

        let join_handle = tokio::spawn(run_invalidation_loop(
            client,
            l1_weak,
            source_id,
            initial_pubsub,
            shutdown_rx,
        ));

        let handle_inner = Arc::new(ListenerHandleInner {
            shutdown_tx,
            join_handle: tokio::sync::Mutex::new(Some(join_handle)),
        });
        *slot = Some(Arc::clone(&handle_inner));

        InvalidationHandle {
            inner: Some(handle_inner),
        }
    }

    /// Gracefully stops the background invalidation listener, if running.
    pub async fn close(&self) {
        let listener = self.inner.listener.lock().await.take();
        if let Some(listener) = listener {
            let _ = listener.shutdown_tx.send(true);
            let handle = listener.join_handle.lock().await.take();
            if let Some(handle) = handle {
                let _ = handle.await;
            }
        }
    }

    async fn try_redis_conn(&self, op: &'static str) -> Option<redis::aio::ConnectionManager> {
        let redis_state = self.inner.redis.as_ref()?;

        if let Some(conn) = redis_state.conn_manager.read().clone() {
            return Some(conn);
        }

        let _guard = redis_state.connect_lock.lock().await;
        if let Some(conn) = redis_state.conn_manager.read().clone() {
            return Some(conn);
        }

        let config = redis::aio::ConnectionManagerConfig::new()
            .set_connection_timeout(Some(Duration::from_secs(1)))
            .set_response_timeout(Some(Duration::from_millis(500)))
            .set_number_of_retries(1)
            .set_min_delay(Duration::from_millis(50))
            .set_max_delay(Duration::from_millis(250));

        match redis_state
            .client
            .get_connection_manager_with_config(config)
            .await
        {
            Ok(conn) => {
                *redis_state.conn_manager.write() = Some(conn.clone());
                Some(conn)
            }
            Err(err) => {
                tracing::warn!(
                    op,
                    error = %err,
                    "redis unavailable; degrading cache operation to L1"
                );
                None
            }
        }
    }

    async fn publish_invalidation(
        &self,
        conn: &mut redis::aio::ConnectionManager,
        event: InvalidationEvent,
    ) {
        let payload = match serde_json::to_vec(&event) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(error = %err, "failed to serialize cache invalidation event");
                return;
            }
        };

        if let Err(err) = conn
            .publish::<_, _, i64>(INVALIDATION_CHANNEL, payload)
            .await
        {
            tracing::warn!(
                channel = INVALIDATION_CHANNEL,
                error = %err,
                "failed to publish cache invalidation event"
            );
        }
    }
}

impl fmt::Debug for JsonStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JsonStore")
            .field("id", &self.inner.id)
            .field("ttl", &self.ttl())
            .field("redis_enabled", &self.is_redis_enabled())
            .field("l1", &self.inner.l1)
            .finish()
    }
}

async fn delete_redis_prefix(
    conn: &mut redis::aio::ConnectionManager,
    prefix: &str,
) -> redis::RedisResult<()> {
    let pattern = format!("{prefix}*");
    let mut cursor: u64 = 0;

    loop {
        let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(REDIS_SCAN_COUNT)
            .query_async(conn)
            .await?;

        if !keys.is_empty() {
            let _: usize = redis::cmd("DEL").arg(&keys).query_async(conn).await?;
        }

        cursor = next_cursor;
        if cursor == 0 {
            return Ok(());
        }
    }
}

async fn connect_and_subscribe(client: &redis::Client) -> anyhow::Result<redis::aio::PubSub> {
    let mut pubsub = tokio::time::timeout(PUBSUB_CONNECT_TIMEOUT, client.get_async_pubsub())
        .await
        .map_err(|_| anyhow::anyhow!("timed out connecting redis pub/sub"))??;

    tokio::time::timeout(
        PUBSUB_CONNECT_TIMEOUT,
        pubsub.subscribe(INVALIDATION_CHANNEL),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out subscribing to redis invalidation channel"))??;

    Ok(pubsub)
}

async fn run_invalidation_loop(
    client: redis::Client,
    l1: Weak<L1Cache>,
    source_id: String,
    mut active_pubsub: Option<redis::aio::PubSub>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut backoff = PUBSUB_INITIAL_BACKOFF;

    loop {
        if *shutdown_rx.borrow() || l1.upgrade().is_none() {
            return;
        }

        let pubsub = match active_pubsub.take() {
            Some(ps) => ps,
            None => {
                let connect_res = tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return;
                        }
                        continue;
                    }
                    res = connect_and_subscribe(&client) => res,
                };

                match connect_res {
                    Ok(ps) => ps,
                    Err(err) => {
                        tracing::warn!(
                            channel = INVALIDATION_CHANNEL,
                            error = %err,
                            retry_ms = backoff.as_millis() as u64,
                            "redis pub/sub reconnect failed; backing off"
                        );
                        if sleep_or_shutdown(&mut shutdown_rx, backoff).await {
                            return;
                        }
                        backoff = (backoff * 2).min(PUBSUB_MAX_BACKOFF);
                        continue;
                    }
                }
            }
        };

        let connected_at = Instant::now();
        let mut stream = pubsub.into_on_message();

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        return;
                    }
                }
                maybe_msg = stream.next() => {
                    match maybe_msg {
                        Some(msg) => {
                            let Some(l1_strong) = l1.upgrade() else {
                                return;
                            };
                            backoff = PUBSUB_INITIAL_BACKOFF;
                            if let Ok(payload) = msg.get_payload::<Vec<u8>>() {
                                apply_invalidation(&l1_strong, &source_id, &payload);
                            }
                        }
                        None => {
                            if *shutdown_rx.borrow() || l1.upgrade().is_none() {
                                return;
                            }
                            if connected_at.elapsed() >= Duration::from_secs(1) {
                                backoff = PUBSUB_INITIAL_BACKOFF;
                            }
                            tracing::warn!(
                                channel = INVALIDATION_CHANNEL,
                                retry_ms = backoff.as_millis() as u64,
                                "redis pub/sub stream disconnected; scheduling reconnect"
                            );
                            if sleep_or_shutdown(&mut shutdown_rx, backoff).await {
                                return;
                            }
                            backoff = (backoff * 2).min(PUBSUB_MAX_BACKOFF);
                            break;
                        }
                    }
                }
            }
        }
    }
}

/// Sleeps for `duration`, returning `true` if shutdown was signaled early.
async fn sleep_or_shutdown(shutdown_rx: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    tokio::select! {
        changed = shutdown_rx.changed() => changed.is_err() || *shutdown_rx.borrow(),
        _ = tokio::time::sleep(duration) => false,
    }
}

fn apply_invalidation(l1: &L1Cache, self_id: &str, payload: &[u8]) {
    let Ok(event) = serde_json::from_slice::<InvalidationEvent>(payload) else {
        tracing::debug!("ignoring malformed cache invalidation payload");
        return;
    };
    if event.source == self_id {
        return;
    }
    if let Some(prefix) = event.prefix.as_deref() {
        l1.delete_prefix(prefix);
    } else if let Some(key) = event.key.as_deref().filter(|k| !k.is_empty()) {
        l1.delete(key);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;

    use super::*;
    use crate::l1::DEFAULT_TTL;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
    struct CachedSettings {
        chat_model: String,
    }

    // -------------------------------------------------------------------------
    // Minimal in-process RESP2 mock Redis server for deterministic end-to-end
    // testing of real `redis::Client`, `ConnectionManager`, and `PubSub`.
    // -------------------------------------------------------------------------

    #[derive(Default)]
    struct MockRedisState {
        kv: HashMap<String, Vec<u8>>,
        subscribers: HashMap<String, Vec<mpsc::UnboundedSender<Vec<u8>>>>,
    }

    struct MockRedisServer {
        addr: SocketAddr,
        state: Arc<RwLock<MockRedisState>>,
        shutdown_tx: watch::Sender<bool>,
    }

    impl MockRedisServer {
        async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock redis");
            let addr = listener.local_addr().expect("mock redis addr");
            let state = Arc::new(RwLock::new(MockRedisState::default()));
            let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

            let state_clone = Arc::clone(&state);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else {
                                break;
                            };
                            let conn_state = Arc::clone(&state_clone);
                            let conn_shutdown = shutdown_rx.clone();
                            tokio::spawn(handle_mock_conn(stream, conn_state, conn_shutdown));
                        }
                    }
                }
            });

            Self {
                addr,
                state,
                shutdown_tx,
            }
        }

        fn url(&self) -> String {
            format!("redis://{}/", self.addr)
        }

        fn client(&self) -> redis::Client {
            redis::Client::open(self.url()).expect("open mock redis client")
        }

        fn delete_direct(&self, key: &str) {
            self.state.write().kv.remove(key);
        }

        fn shutdown(&self) {
            let _ = self.shutdown_tx.send(true);
        }
    }

    impl Drop for MockRedisServer {
        fn drop(&mut self) {
            let _ = self.shutdown_tx.send(true);
        }
    }

    async fn read_resp_command(
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    ) -> std::io::Result<Option<Vec<Vec<u8>>>> {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let Some(count_str) = trimmed.strip_prefix('*') else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unexpected RESP frame header: {trimmed}"),
            ));
        };
        let count: usize = count_str
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let mut args = Vec::with_capacity(count);
        for _ in 0..count {
            line.clear();
            reader.read_line(&mut line).await?;
            let len_str = line
                .trim_end_matches(['\r', '\n'])
                .strip_prefix('$')
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "expected bulk length")
                })?;
            let len: usize = len_str
                .parse()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).await?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).await?;
            args.push(buf);
        }
        Ok(Some(args))
    }

    fn encode_bulk(data: &[u8]) -> Vec<u8> {
        let mut out = format!("${}\r\n", data.len()).into_bytes();
        out.extend_from_slice(data);
        out.extend_from_slice(b"\r\n");
        out
    }

    fn encode_pubsub_message(channel: &str, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + channel.len() + payload.len());
        out.extend_from_slice(b"*3\r\n");
        out.extend_from_slice(&encode_bulk(b"message"));
        out.extend_from_slice(&encode_bulk(channel.as_bytes()));
        out.extend_from_slice(&encode_bulk(payload));
        out
    }

    async fn handle_mock_conn(
        stream: TcpStream,
        state: Arc<RwLock<MockRedisState>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let (push_tx, mut push_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let writer_shutdown = shutdown_rx.clone();
        let writer_task = tokio::spawn(async move {
            let mut shutdown_rx = writer_shutdown;
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    msg = push_rx.recv() => {
                        match msg {
                            Some(bytes) => {
                                if write_half.write_all(&bytes).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
            }
        });

        loop {
            let cmd = tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                res = read_resp_command(&mut reader) => match res {
                    Ok(Some(args)) => args,
                    _ => break,
                }
            };

            if cmd.is_empty() {
                continue;
            }

            let op = String::from_utf8_lossy(&cmd[0]).to_ascii_uppercase();
            let reply = match op.as_str() {
                "CLIENT" => b"+OK\r\n".to_vec(),
                "PING" => {
                    if let Some(arg) = cmd.get(1) {
                        encode_bulk(arg)
                    } else {
                        b"+PONG\r\n".to_vec()
                    }
                }
                "GET" => {
                    let key = String::from_utf8_lossy(&cmd[1]);
                    match state.read().kv.get(key.as_ref()) {
                        Some(val) => encode_bulk(val),
                        None => b"$-1\r\n".to_vec(),
                    }
                }
                "MGET" => {
                    let guard = state.read();
                    let mut out = format!("*{}\r\n", cmd.len().saturating_sub(1)).into_bytes();
                    for raw_key in &cmd[1..] {
                        let key = String::from_utf8_lossy(raw_key);
                        match guard.kv.get(key.as_ref()) {
                            Some(val) => out.extend_from_slice(&encode_bulk(val)),
                            None => out.extend_from_slice(b"$-1\r\n"),
                        }
                    }
                    out
                }
                "SET" => {
                    let key = String::from_utf8_lossy(&cmd[1]).into_owned();
                    let val = cmd[2].clone();
                    state.write().kv.insert(key, val);
                    b"+OK\r\n".to_vec()
                }
                "DEL" => {
                    let mut guard = state.write();
                    let mut deleted = 0usize;
                    for raw_key in &cmd[1..] {
                        let key = String::from_utf8_lossy(raw_key);
                        if guard.kv.remove(key.as_ref()).is_some() {
                            deleted += 1;
                        }
                    }
                    format!(":{deleted}\r\n").into_bytes()
                }
                "SCAN" => {
                    let mut pattern = String::from("*");
                    let mut idx = 2;
                    while idx + 1 < cmd.len() {
                        let flag = String::from_utf8_lossy(&cmd[idx]).to_ascii_uppercase();
                        if flag == "MATCH" {
                            pattern = String::from_utf8_lossy(&cmd[idx + 1]).into_owned();
                            idx += 2;
                        } else {
                            idx += 2;
                        }
                    }
                    let prefix = pattern.trim_end_matches('*');
                    let matched: Vec<String> = state
                        .read()
                        .kv
                        .keys()
                        .filter(|k| prefix.is_empty() || k.starts_with(prefix))
                        .cloned()
                        .collect();
                    let mut out = format!("*2\r\n$1\r\n0\r\n*{}\r\n", matched.len()).into_bytes();
                    for k in matched {
                        out.extend_from_slice(&encode_bulk(k.as_bytes()));
                    }
                    out
                }
                "SUBSCRIBE" => {
                    let mut out = Vec::new();
                    let mut guard = state.write();
                    for (idx, raw_channel) in cmd[1..].iter().enumerate() {
                        let channel = String::from_utf8_lossy(raw_channel).into_owned();
                        guard
                            .subscribers
                            .entry(channel.clone())
                            .or_default()
                            .push(push_tx.clone());
                        out.extend_from_slice(b"*3\r\n");
                        out.extend_from_slice(&encode_bulk(b"subscribe"));
                        out.extend_from_slice(&encode_bulk(channel.as_bytes()));
                        out.extend_from_slice(format!(":{}\r\n", idx + 1).as_bytes());
                    }
                    out
                }
                "PUBLISH" => {
                    let channel = String::from_utf8_lossy(&cmd[1]).into_owned();
                    let payload = &cmd[2];
                    let frame = encode_pubsub_message(&channel, payload);
                    let mut guard = state.write();
                    let mut delivered = 0usize;
                    if let Some(subs) = guard.subscribers.get_mut(&channel) {
                        subs.retain(|tx| {
                            if tx.send(frame.clone()).is_ok() {
                                delivered += 1;
                                true
                            } else {
                                false
                            }
                        });
                    }
                    format!(":{delivered}\r\n").into_bytes()
                }
                _ => b"+OK\r\n".to_vec(),
            };

            if push_tx.send(reply).is_err() {
                break;
            }
        }

        drop(push_tx);
        let _ = writer_task.await;
    }

    async fn eventually<F, Fut>(mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if check().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition was not met before timeout");
    }

    // -------------------------------------------------------------------------
    // L1-only mode tests
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn l1_only_json_roundtrip_prefix_delete_and_ttl() {
        let store = JsonStore::new(None, Duration::ZERO);
        assert!(!store.is_redis_enabled());
        assert_eq!(store.ttl(), DEFAULT_TTL);

        // Starting invalidation listener in L1-only mode is a clean no-op.
        let handle = store.start_invalidation_listener().await;
        assert!(!handle.is_active());
        handle.shutdown().await;

        let settings = CachedSettings {
            chat_model: "gpt-5".to_owned(),
        };
        store
            .set_json("settings:user:u1", &settings)
            .await
            .expect("set_json");

        let got: Option<CachedSettings> = store.get_json("settings:user:u1").await.expect("get");
        assert_eq!(got, Some(settings));

        // Missing key returns Ok(None).
        let miss: Option<CachedSettings> = store.get_json("settings:user:missing").await.unwrap();
        assert_eq!(miss, None);

        // Delete removes key.
        store.delete("settings:user:u1").await.unwrap();
        let after_del: Option<CachedSettings> = store.get_json("settings:user:u1").await.unwrap();
        assert_eq!(after_del, None);

        // Prefix deletion.
        store
            .set_json("mem:u1:a", &vec!["one".to_owned()])
            .await
            .unwrap();
        store
            .set_json("mem:u1:b", &vec!["two".to_owned()])
            .await
            .unwrap();
        store
            .set_json("mem:u2:a", &vec!["keep".to_owned()])
            .await
            .unwrap();

        store.delete_prefix("mem:u1:").await.unwrap();
        assert_eq!(
            store.get_json::<Vec<String>>("mem:u1:a").await.unwrap(),
            None
        );
        assert_eq!(
            store.get_json::<Vec<String>>("mem:u1:b").await.unwrap(),
            None
        );
        assert_eq!(
            store.get_json::<Vec<String>>("mem:u2:a").await.unwrap(),
            Some(vec!["keep".to_owned()])
        );

        // update_ttl clears L1 and applies new short TTL.
        store.update_ttl(Duration::from_millis(30));
        assert_eq!(store.ttl(), Duration::from_millis(30));
        assert_eq!(
            store.get_json::<Vec<String>>("mem:u2:a").await.unwrap(),
            None
        );

        store.set_json("ephemeral", &42u32).await.unwrap();
        assert_eq!(store.get_json::<u32>("ephemeral").await.unwrap(), Some(42));
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert_eq!(store.get_json::<u32>("ephemeral").await.unwrap(), None);
    }

    #[tokio::test]
    async fn l1_only_deserialization_error_propagates() {
        let store = JsonStore::in_memory(Duration::from_secs(60));
        store
            .set_json("wrong_type", &"just a string")
            .await
            .unwrap();
        let err = store.get_json::<CachedSettings>("wrong_type").await;
        assert!(err.is_err(), "expected JSON deserialization error");
    }

    #[tokio::test]
    async fn l1_only_concurrent_access() {
        let store = JsonStore::in_memory(Duration::from_secs(60));
        let mut tasks = Vec::new();

        for t in 0..8usize {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                for i in 0..100usize {
                    let key = format!("concurrent:{t}:{i}");
                    let val = CachedSettings {
                        chat_model: format!("model-{t}-{i}"),
                    };
                    store.set_json(&key, &val).await.unwrap();
                    let got: Option<CachedSettings> = store.get_json(&key).await.unwrap();
                    assert_eq!(got, Some(val));
                    if i % 10 == 0 {
                        store.delete(&key).await.unwrap();
                    }
                }
                store
                    .delete_prefix(&format!("concurrent:{t}:"))
                    .await
                    .unwrap();
            }));
        }

        for task in tasks {
            task.await.expect("task panicked");
        }
    }

    // -------------------------------------------------------------------------
    // Graceful degradation tests (Redis configured but unavailable / dropped)
    // -------------------------------------------------------------------------

    #[tokio::test]
    async fn graceful_degradation_when_redis_unreachable() {
        // Bind and immediately drop a listener to obtain an unused localhost port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unused_addr = listener.local_addr().unwrap();
        drop(listener);

        let client = redis::Client::open(format!("redis://{unused_addr}/")).unwrap();
        let store = JsonStore::new(Some(client), Duration::from_secs(60));
        assert!(store.is_redis_enabled());

        // Listener degrades cleanly when Redis is down and can be closed cleanly.
        let handle = store.start_invalidation_listener().await;
        assert!(handle.is_active());

        // set_json must populate L1 without failing despite Redis being unreachable.
        let val = CachedSettings {
            chat_model: "local-fallback".to_owned(),
        };
        store.set_json("settings:user:offline", &val).await.unwrap();

        // L1 hit succeeds.
        let hit: Option<CachedSettings> = store.get_json("settings:user:offline").await.unwrap();
        assert_eq!(hit, Some(val));

        // L1 miss degrades gracefully to Ok(None) instead of returning Redis I/O error.
        let miss: Option<CachedSettings> = store.get_json("settings:user:missing").await.unwrap();
        assert_eq!(miss, None);

        // delete and delete_prefix still evict L1 cleanly.
        store.delete("settings:user:offline").await.unwrap();
        assert_eq!(
            store
                .get_json::<CachedSettings>("settings:user:offline")
                .await
                .unwrap(),
            None
        );

        store.set_json("pref:a", &1u32).await.unwrap();
        store.delete_prefix("pref:").await.unwrap();
        assert_eq!(store.get_json::<u32>("pref:a").await.unwrap(), None);

        store.close().await;
    }

    // -------------------------------------------------------------------------
    // Direct ports of Go's `jsonstore_test.go` using in-process mock Redis
    // -------------------------------------------------------------------------

    /// Port of Go's `TestJSONStoreRetainsLocalValueAfterSet`.
    #[tokio::test]
    async fn retains_local_value_after_set() {
        let server = MockRedisServer::start().await;
        let store = JsonStore::new(Some(server.client()), Duration::from_secs(60));
        let _listener = store.start_invalidation_listener().await;

        store
            .set_json(
                "settings:user:user-1",
                &CachedSettings {
                    chat_model: "gpt-5".to_owned(),
                },
            )
            .await
            .unwrap();

        // Delete the key directly in Redis bypassing store invalidation.
        server.delete_direct("settings:user:user-1");

        let snapshot: Option<CachedSettings> = store
            .get_json("settings:user:user-1")
            .await
            .expect("get cached value");
        assert_eq!(
            snapshot,
            Some(CachedSettings {
                chat_model: "gpt-5".to_owned(),
            }),
            "expected L1 cache hit after direct Redis key deletion"
        );

        store.close().await;
    }

    /// Port of Go's `TestJSONStoreRemoteInvalidation`.
    #[tokio::test]
    async fn remote_invalidation_on_set() {
        let server = MockRedisServer::start().await;
        let store_one = JsonStore::new(Some(server.client()), Duration::from_secs(60));
        let store_two = JsonStore::new(Some(server.client()), Duration::from_secs(60));

        store_one.start_invalidation_listener().await;
        store_two.start_invalidation_listener().await;

        store_one
            .set_json(
                "settings:user:user-1",
                &CachedSettings {
                    chat_model: "gpt-5-mini".to_owned(),
                },
            )
            .await
            .unwrap();

        let initial: Option<CachedSettings> = store_two
            .get_json("settings:user:user-1")
            .await
            .expect("warm second store");
        assert_eq!(
            initial,
            Some(CachedSettings {
                chat_model: "gpt-5-mini".to_owned(),
            })
        );

        store_one
            .set_json(
                "settings:user:user-1",
                &CachedSettings {
                    chat_model: "claude-sonnet".to_owned(),
                },
            )
            .await
            .unwrap();

        eventually(|| async {
            matches!(
                store_two
                    .get_json::<CachedSettings>("settings:user:user-1")
                    .await,
                Ok(Some(v)) if v.chat_model == "claude-sonnet"
            )
        })
        .await;

        store_one.close().await;
        store_two.close().await;
    }

    /// Port of Go's `TestJSONStoreDeletePrefixInvalidatesOtherStores`.
    #[tokio::test]
    async fn delete_prefix_invalidates_other_stores() {
        let server = MockRedisServer::start().await;
        let store_one = JsonStore::new(Some(server.client()), Duration::from_secs(60));
        let store_two = JsonStore::new(Some(server.client()), Duration::from_secs(60));

        store_one.start_invalidation_listener().await;
        store_two.start_invalidation_listener().await;

        let prefix = "memory:keymemories:user:user-1:";
        let keys = [format!("{prefix}limit:1"), format!("{prefix}limit:50")];

        for key in &keys {
            store_one
                .set_json(key, &vec!["remember this".to_owned()])
                .await
                .unwrap();
            let cached: Option<Vec<String>> = store_two.get_json(key).await.unwrap();
            assert_eq!(cached, Some(vec!["remember this".to_owned()]));
        }

        store_one.delete_prefix(prefix).await.unwrap();

        eventually(|| async {
            for key in &keys {
                match store_two.get_json::<Vec<String>>(key).await {
                    Ok(None) => {}
                    _ => return false,
                }
            }
            true
        })
        .await;

        store_one.close().await;
        store_two.close().await;
    }

    /// Port of Go's `TestJSONStoreDeleteInvalidatesOtherStores`.
    #[tokio::test]
    async fn delete_invalidates_other_stores() {
        let server = MockRedisServer::start().await;
        let store_one = JsonStore::new(Some(server.client()), Duration::from_secs(60));
        let store_two = JsonStore::new(Some(server.client()), Duration::from_secs(60));

        store_one.start_invalidation_listener().await;
        store_two.start_invalidation_listener().await;

        store_one
            .set_json(
                "settings:user:user-2",
                &CachedSettings {
                    chat_model: "gpt-4.1".to_owned(),
                },
            )
            .await
            .unwrap();

        let cached: Option<CachedSettings> =
            store_two.get_json("settings:user:user-2").await.unwrap();
        assert_eq!(
            cached,
            Some(CachedSettings {
                chat_model: "gpt-4.1".to_owned(),
            })
        );

        store_one.delete("settings:user:user-2").await.unwrap();

        eventually(|| async {
            matches!(
                store_two
                    .get_json::<CachedSettings>("settings:user:user-2")
                    .await,
                Ok(None)
            )
        })
        .await;

        store_one.close().await;
        store_two.close().await;
    }

    #[tokio::test]
    async fn graceful_degradation_when_redis_drops_mid_flight() {
        let server = MockRedisServer::start().await;
        let store = JsonStore::new(Some(server.client()), Duration::from_secs(60));
        store.start_invalidation_listener().await;

        let val = CachedSettings {
            chat_model: "before-outage".to_owned(),
        };
        store.set_json("settings:user:drop", &val).await.unwrap();

        // Shut down mock Redis while connection manager and listener are active.
        server.shutdown();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // L1 hit still works.
        assert_eq!(
            store
                .get_json::<CachedSettings>("settings:user:drop")
                .await
                .unwrap(),
            Some(val)
        );

        // L1 miss degrades cleanly to Ok(None) despite Redis outage.
        assert_eq!(
            store
                .get_json::<CachedSettings>("settings:user:uncached")
                .await
                .unwrap(),
            None
        );

        // Subsequent writes still populate L1 without erroring.
        let updated = CachedSettings {
            chat_model: "during-outage".to_owned(),
        };
        store
            .set_json("settings:user:drop", &updated)
            .await
            .unwrap();
        assert_eq!(
            store
                .get_json::<CachedSettings>("settings:user:drop")
                .await
                .unwrap(),
            Some(updated)
        );

        store.close().await;
    }

    #[test]
    fn apply_invalidation_filters_self_and_malformed_payloads() {
        let l1 = L1Cache::new(Duration::from_secs(60));
        l1.set("k1", b"v1".to_vec());
        l1.set("p:1", b"a".to_vec());
        l1.set("p:2", b"b".to_vec());

        // Malformed JSON is ignored.
        apply_invalidation(&l1, "self-id", b"{not json");
        assert_eq!(l1.len(), 3);

        // Self-originated invalidation is ignored.
        let self_event = serde_json::to_vec(&InvalidationEvent {
            source: "self-id".to_owned(),
            key: Some("k1".to_owned()),
            prefix: None,
        })
        .unwrap();
        apply_invalidation(&l1, "self-id", &self_event);
        assert!(l1.get("k1").is_some());

        // Peer key invalidation evicts only that key.
        let peer_key = serde_json::to_vec(&InvalidationEvent {
            source: "peer-id".to_owned(),
            key: Some("k1".to_owned()),
            prefix: None,
        })
        .unwrap();
        apply_invalidation(&l1, "self-id", &peer_key);
        assert!(l1.get("k1").is_none());
        assert_eq!(l1.len(), 2);

        // Peer prefix invalidation evicts matching prefix.
        let peer_prefix = serde_json::to_vec(&InvalidationEvent {
            source: "peer-id".to_owned(),
            key: None,
            prefix: Some("p:".to_owned()),
        })
        .unwrap();
        apply_invalidation(&l1, "self-id", &peer_prefix);
        assert!(l1.is_empty());
    }

    #[tokio::test]
    async fn batch_get_and_set_many_json_uses_single_mget_and_warms_l1() {
        let server = MockRedisServer::start().await;
        let writer = JsonStore::new(Some(server.client()), DEFAULT_TTL);
        let reader = JsonStore::new(Some(server.client()), DEFAULT_TTL);

        writer
            .set_many_json(&[
                ("score:a".to_string(), 0.92f64),
                ("score:b".to_string(), 0.18f64),
            ])
            .await
            .unwrap();

        let keys = vec![
            "score:a".to_string(),
            "score:missing".to_string(),
            "score:b".to_string(),
        ];
        let vals = reader.get_many_json::<f64>(&keys).await;
        assert_eq!(vals, vec![Some(0.92), None, Some(0.18)]);

        // Removing from Redis still serves from reader's warmed L1.
        server.delete_direct("score:a");
        let vals2 = reader.get_many_json::<f64>(&keys).await;
        assert_eq!(vals2, vec![Some(0.92), None, Some(0.18)]);

        writer.close().await;
        reader.close().await;
        server.shutdown();
    }
}
