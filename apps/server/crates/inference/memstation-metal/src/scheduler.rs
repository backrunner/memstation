//! 3-tier unified priority GPU scheduler (`Interactive > Prewarm > Background`):
//! 1. Interactive preemption: Priority 0 (rerank, cascade, query embed, model sync) runs ahead
//!    of Priority 1 (speculative query-prefix KV prewarm) and Priority 2 (background bulk
//!    document embedding), preempting background embedding work between micro-batches.
//! 2. Cross-request coalescing: queued rerank jobs for the same `(model_id, query)` or
//!    interactive embed jobs for the same `(model_id, input_type, dimensions)` execute jointly.
//! 3. Deduplicated speculative prewarm for `(model_id, query)` delta KV caches.

use crate::config::{
    CascadeMeta, CascadeOutput, EmbedInputType, EmbedMeta, RerankMeta, RerankResult,
};
use crate::engine::{
    EmbedStepResult, EmbeddingEngine, PreparedEmbed, PreparedRerank, RerankEngine,
};
use crate::error::{MetalError, Result};
use parking_lot::{Condvar, Mutex};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use tokio::sync::oneshot;

/// 3-tier GPU scheduling priority (`Interactive > Prewarm > Background`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    Interactive = 0,
    Prewarm = 1,
    Background = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CoalesceKey {
    Rerank {
        model_id: String,
        query: String,
    },
    Embed {
        model_id: String,
        input_type: EmbedInputType,
        dimensions: usize,
    },
    Prewarm {
        model_id: String,
        query: String,
    },
}

enum JobKind {
    Callable {
        f: Box<dyn FnOnce() + Send + 'static>,
    },
    Prewarm {
        engine: Arc<RerankEngine>,
        query: String,
        q_tail_ids: Vec<u32>,
        reply: Option<oneshot::Sender<Result<bool>>>,
    },
    Rerank {
        engine: Arc<RerankEngine>,
        prepared: PreparedRerank,
        reply: oneshot::Sender<Result<(Vec<f64>, RerankMeta)>>,
    },
    RerankCascade {
        stage1: Arc<RerankEngine>,
        stage2: Option<Arc<RerankEngine>>,
        prep1: PreparedRerank,
        documents: Vec<String>,
        document_ids: Option<Vec<String>>,
        promote_k: usize,
        reply: oneshot::Sender<Result<CascadeOutput>>,
    },
    Embed {
        engine: Arc<EmbeddingEngine>,
        prepared: PreparedEmbed,
        dimensions: Option<usize>,
        next_batch_idx: usize,
        partial_vectors: Option<Vec<Option<Vec<f32>>>>,
        reply: oneshot::Sender<Result<(Vec<Vec<f32>>, EmbedMeta)>>,
    },
}

struct GpuJob {
    priority: Priority,
    seq: u64,
    coalesce_key: Option<CoalesceKey>,
    kind: JobKind,
}

// BinaryHeap is a max-heap, so invert ordering so lowest (priority, seq) pops first.
impl PartialEq for GpuJob {
    fn eq(&self, other: &Self) -> bool {
        self.priority == other.priority && self.seq == other.seq
    }
}
impl Eq for GpuJob {}
impl PartialOrd for GpuJob {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for GpuJob {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .priority
            .cmp(&self.priority)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

struct SchedulerState {
    heap: BinaryHeap<GpuJob>,
    pending_prewarms: HashSet<(String, String)>,
    seq: u64,
    closed: bool,
}

struct WorkerExit(Arc<(Mutex<SchedulerState>, Condvar)>);

impl Drop for WorkerExit {
    fn drop(&mut self) {
        let (lock, _) = &*self.0;
        let mut state = lock.lock();
        state.closed = true;
        state.pending_prewarms.clear();
        let pending = std::mem::take(&mut state.heap);
        drop(state);
        drop(pending);
    }
}

/// Dedicated single-Metal-queue 3-tier priority GPU scheduler.
pub struct PriorityGPUScheduler {
    shared: Arc<(Mutex<SchedulerState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl PriorityGPUScheduler {
    pub fn new() -> Self {
        let shared = Arc::new((
            Mutex::new(SchedulerState {
                heap: BinaryHeap::new(),
                pending_prewarms: HashSet::new(),
                seq: 0,
                closed: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = shared.clone();
        let handle = thread::Builder::new()
            .name("memstation-metal-gpu".to_string())
            .spawn(move || {
                // On unwind the engine may be inconsistent. Drop queued senders and
                // reject future work instead of leaving callers waiting on a dead thread.
                let _exit = WorkerExit(worker_shared.clone());
                run_loop(worker_shared);
            })
            .expect("failed to spawn memstation-metal-gpu scheduler thread");
        Self {
            shared,
            thread: Mutex::new(Some(handle)),
        }
    }

    /// Run an arbitrary synchronous closure on the GPU thread at `priority` (e.g. model load/sync).
    pub fn submit_callable<T, F>(&self, priority: Priority, f: F) -> oneshot::Receiver<Result<T>>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let boxed: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
            let res = f();
            let _ = tx.send(res);
        });
        if !self.push_job(priority, None, JobKind::Callable { f: boxed }) {
            let (tx2, rx2) = oneshot::channel();
            let _ = tx2.send(Err(MetalError::SchedulerShutdown));
            return rx2;
        }
        rx
    }

    /// Submit a rerank pass (coalesces concurrent requests sharing `(model_id, query)`).
    pub fn submit_rerank(
        &self,
        priority: Priority,
        engine: Arc<RerankEngine>,
        prepared: PreparedRerank,
    ) -> oneshot::Receiver<Result<(Vec<f64>, RerankMeta)>> {
        let (tx, rx) = oneshot::channel();
        let key = Some(CoalesceKey::Rerank {
            model_id: engine.model_id().to_string(),
            query: prepared.query.clone(),
        });
        if !self.push_job(
            priority,
            key,
            JobKind::Rerank {
                engine,
                prepared,
                reply: tx,
            },
        ) {
            let (tx2, rx2) = oneshot::channel();
            let _ = tx2.send(Err(MetalError::SchedulerShutdown));
            return rx2;
        }
        rx
    }

    /// Submit a single-call two-stage rerank cascade on the GPU thread.
    pub fn submit_cascade(
        &self,
        stage1: Arc<RerankEngine>,
        stage2: Option<Arc<RerankEngine>>,
        prep1: PreparedRerank,
        documents: Vec<String>,
        document_ids: Option<Vec<String>>,
        promote_k: usize,
    ) -> oneshot::Receiver<Result<CascadeOutput>> {
        let (tx, rx) = oneshot::channel();
        if !self.push_job(
            Priority::Interactive,
            None,
            JobKind::RerankCascade {
                stage1,
                stage2,
                prep1,
                documents,
                document_ids,
                promote_k,
                reply: tx,
            },
        ) {
            let (tx2, rx2) = oneshot::channel();
            let _ = tx2.send(Err(MetalError::SchedulerShutdown));
            return rx2;
        }
        rx
    }

    /// Submit an embedding pass. `Interactive` requests coalesce on `(model_id, input_type, dims)`;
    /// `Background` requests yield cleanly between micro-batches if higher-priority work arrives.
    pub fn submit_embed(
        &self,
        priority: Priority,
        engine: Arc<EmbeddingEngine>,
        prepared: PreparedEmbed,
        dimensions: Option<usize>,
    ) -> oneshot::Receiver<Result<(Vec<Vec<f32>>, EmbedMeta)>> {
        let (tx, rx) = oneshot::channel();
        let key = if priority == Priority::Interactive {
            Some(CoalesceKey::Embed {
                model_id: engine.model_id().to_string(),
                input_type: prepared.input_type,
                dimensions: engine.effective_dimensions(dimensions),
            })
        } else {
            None
        };
        if !self.push_job(
            priority,
            key,
            JobKind::Embed {
                engine,
                prepared,
                dimensions,
                next_batch_idx: 0,
                partial_vectors: None,
                reply: tx,
            },
        ) {
            let (tx2, rx2) = oneshot::channel();
            let _ = tx2.send(Err(MetalError::SchedulerShutdown));
            return rx2;
        }
        rx
    }

    /// Submit deduplicated speculative delta-KV prewarm for `(engine, query)`.
    /// Returns `Some(rx)` if scheduled, or `None` if already cached/in-flight/skipped.
    pub fn submit_prewarm(
        &self,
        engine: Arc<RerankEngine>,
        query: String,
        q_tail_ids: Vec<u32>,
        priority: Priority,
    ) -> Option<oneshot::Receiver<Result<bool>>> {
        if query.is_empty()
            || engine.profile().doc_first
            || !engine.config().use_prefix_cache
            || engine.has_cached_query_kv(&query)
        {
            return None;
        }
        let dedup_key = (engine.model_id().to_string(), query.clone());
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock();
        if st.closed || st.pending_prewarms.contains(&dedup_key) {
            return None;
        }
        st.pending_prewarms.insert(dedup_key);
        st.seq += 1;
        let seq = st.seq;
        let (tx, rx) = oneshot::channel();
        let ckey = Some(CoalesceKey::Prewarm {
            model_id: engine.model_id().to_string(),
            query: query.clone(),
        });
        st.heap.push(GpuJob {
            priority,
            seq,
            coalesce_key: ckey,
            kind: JobKind::Prewarm {
                engine,
                query,
                q_tail_ids,
                reply: Some(tx),
            },
        });
        cvar.notify_one();
        Some(rx)
    }

    fn push_job(
        &self,
        priority: Priority,
        coalesce_key: Option<CoalesceKey>,
        kind: JobKind,
    ) -> bool {
        let (lock, cvar) = &*self.shared;
        let mut st = lock.lock();
        if st.closed {
            return false;
        }
        st.seq += 1;
        let seq = st.seq;
        st.heap.push(GpuJob {
            priority,
            seq,
            coalesce_key,
            kind,
        });
        cvar.notify_one();
        true
    }

    pub fn shutdown(&self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut st = lock.lock();
            st.closed = true;
            cvar.notify_all();
        }
        let handle = self.thread.lock().take();
        if let Some(handle) = handle
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Default for PriorityGPUScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PriorityGPUScheduler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn has_higher_priority_waiting(
    shared: &(Mutex<SchedulerState>, Condvar),
    current: Priority,
) -> bool {
    let st = shared.0.lock();
    st.heap.peek().is_some_and(|top| top.priority < current)
}

fn drain_matching(
    shared: &(Mutex<SchedulerState>, Condvar),
    priority: Priority,
    key: Option<&CoalesceKey>,
    max_extra: usize,
) -> Vec<GpuJob> {
    let Some(target_key) = key else {
        return Vec::new();
    };
    let mut st = shared.0.lock();
    let mut matched = Vec::new();
    let mut remaining = Vec::with_capacity(st.heap.len());
    while let Some(item) = st.heap.pop() {
        let same = matched.len() < max_extra
            && item.priority == priority
            && item.coalesce_key.as_ref() == Some(target_key);
        if same {
            matched.push(item);
        } else {
            remaining.push(item);
        }
    }
    for item in remaining {
        st.heap.push(item);
    }
    matched
}

fn run_loop(shared: Arc<(Mutex<SchedulerState>, Condvar)>) {
    loop {
        let job = {
            let (lock, cvar) = &*shared;
            let mut st = lock.lock();
            while st.heap.is_empty() && !st.closed {
                cvar.wait(&mut st);
            }
            if st.closed && st.heap.is_empty() {
                return;
            }
            match st.heap.pop() {
                Some(j) => j,
                None => continue,
            }
        };

        let priority = job.priority;
        let seq = job.seq;
        let ckey = job.coalesce_key.clone();

        match job.kind {
            JobKind::Callable { f } => {
                f();
            }
            JobKind::Prewarm {
                engine,
                query,
                q_tail_ids,
                reply,
            } => {
                let res = engine.prewarm_query_kv(&query, Some(&q_tail_ids));
                if let Some(CoalesceKey::Prewarm { model_id, query: q }) = ckey {
                    shared.0.lock().pending_prewarms.remove(&(model_id, q));
                }
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            JobKind::Rerank {
                engine,
                prepared,
                reply,
            } => {
                let peers = drain_matching(&shared, priority, ckey.as_ref(), 7);
                if peers.is_empty() {
                    let res = engine.score_prepared(&prepared);
                    let _ = reply.send(res);
                } else {
                    let mut preps = Vec::with_capacity(1 + peers.len());
                    let mut replies = Vec::with_capacity(1 + peers.len());
                    preps.push(prepared);
                    replies.push(reply);
                    for peer in peers {
                        if let JobKind::Rerank {
                            prepared: p,
                            reply: r,
                            ..
                        } = peer.kind
                        {
                            preps.push(p);
                            replies.push(r);
                        }
                    }
                    match engine.score_coalesced_same_query(&preps) {
                        Ok(outputs) => {
                            for (tx, out) in replies.into_iter().zip(outputs) {
                                let _ = tx.send(Ok(out));
                            }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            for tx in replies {
                                let _ = tx.send(Err(MetalError::GpuExecution(msg.clone())));
                            }
                        }
                    }
                }
            }
            JobKind::RerankCascade {
                stage1,
                stage2,
                prep1,
                documents,
                document_ids,
                promote_k,
                reply,
            } => {
                let res = run_cascade(stage1, stage2, prep1, documents, document_ids, promote_k);
                let _ = reply.send(res);
            }
            JobKind::Embed {
                engine,
                prepared,
                dimensions,
                next_batch_idx,
                partial_vectors,
                reply,
            } => {
                if next_batch_idx == 0 && priority == Priority::Interactive && ckey.is_some() {
                    let peers = drain_matching(&shared, priority, ckey.as_ref(), 7);
                    if !peers.is_empty() {
                        let mut preps = Vec::with_capacity(1 + peers.len());
                        let mut replies = Vec::with_capacity(1 + peers.len());
                        preps.push(prepared);
                        replies.push(reply);
                        for peer in peers {
                            if let JobKind::Embed {
                                prepared: p,
                                reply: r,
                                ..
                            } = peer.kind
                            {
                                preps.push(p);
                                replies.push(r);
                            }
                        }
                        match engine.embed_coalesced(&preps, dimensions) {
                            Ok(outputs) => {
                                for (tx, out) in replies.into_iter().zip(outputs) {
                                    let _ = tx.send(Ok(out));
                                }
                            }
                            Err(err) => {
                                let msg = err.to_string();
                                for tx in replies {
                                    let _ = tx.send(Err(MetalError::GpuExecution(msg.clone())));
                                }
                            }
                        }
                        continue;
                    }
                }

                let check_yield = || has_higher_priority_waiting(&shared, priority);
                let yield_fn: Option<&dyn Fn() -> bool> = if priority == Priority::Background {
                    Some(&check_yield)
                } else {
                    None
                };

                match engine.embed_prepared(
                    &prepared,
                    dimensions,
                    yield_fn,
                    next_batch_idx,
                    partial_vectors,
                ) {
                    Ok(EmbedStepResult::Completed { vectors, meta }) => {
                        let _ = reply.send(Ok((vectors, meta)));
                    }
                    Ok(EmbedStepResult::Yielded {
                        next_batch_idx: next_idx,
                        partial_vectors: partial,
                    }) => {
                        // Re-enqueue continuation with original sequence so interactive jobs run immediately.
                        let (lock, cvar) = &*shared;
                        let mut st = lock.lock();
                        st.heap.push(GpuJob {
                            priority,
                            seq,
                            coalesce_key: None,
                            kind: JobKind::Embed {
                                engine,
                                prepared,
                                dimensions,
                                next_batch_idx: next_idx,
                                partial_vectors: Some(partial),
                                reply,
                            },
                        });
                        cvar.notify_one();
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
        }
    }
}

fn run_cascade(
    stage1: Arc<RerankEngine>,
    stage2: Option<Arc<RerankEngine>>,
    prep1: PreparedRerank,
    documents: Vec<String>,
    document_ids: Option<Vec<String>>,
    promote_k: usize,
) -> Result<CascadeOutput> {
    let (s1_scores, s1_meta) = stage1.score_prepared(&prep1)?;
    let mut s1_order: Vec<usize> = (0..s1_scores.len()).collect();
    if let Some(ref doc_ids) = document_ids
        && doc_ids.len() == s1_scores.len()
    {
        s1_order.sort_by(|&a, &b| {
            s1_scores[b]
                .total_cmp(&s1_scores[a])
                .then_with(|| doc_ids[a].cmp(&doc_ids[b]))
        });
    } else {
        s1_order.sort_by(|&a, &b| {
            s1_scores[b]
                .total_cmp(&s1_scores[a])
                .then_with(|| a.cmp(&b))
        });
    }

    let k = if s1_order.is_empty() {
        0
    } else {
        promote_k.max(1).min(s1_order.len())
    };
    let promoted_indices = &s1_order[..k];

    let mut stage2_results = Vec::new();
    let mut s2_meta = RerankMeta::default();
    let mut stage2_error = None;

    match stage2.as_ref() {
        None => {
            stage2_error = Some("stage2 model is not loaded".to_string());
        }
        Some(eng2) if !promoted_indices.is_empty() => {
            let promoted_docs: Vec<String> = promoted_indices
                .iter()
                .map(|&idx| documents[idx].clone())
                .collect();
            match eng2
                .prepare(&prep1.query, &promoted_docs)
                .and_then(|prep2| eng2.score_prepared(&prep2))
            {
                Ok((s2_scores, m2)) => {
                    s2_meta = m2;
                    let mut s2_order: Vec<usize> = (0..s2_scores.len()).collect();
                    s2_order.sort_by(|&a, &b| {
                        s2_scores[b]
                            .total_cmp(&s2_scores[a])
                            .then_with(|| promoted_indices[a].cmp(&promoted_indices[b]))
                    });
                    stage2_results = s2_order
                        .into_iter()
                        .map(|j| RerankResult {
                            index: promoted_indices[j],
                            relevance_score: s2_scores[j],
                        })
                        .collect();
                }
                Err(err) => {
                    stage2_error = Some(err.to_string());
                }
            }
        }
        Some(_) => {}
    }

    let stage1_results = s1_order
        .iter()
        .map(|&i| RerankResult {
            index: i,
            relevance_score: s1_scores[i],
        })
        .collect();

    Ok(CascadeOutput {
        stage1_model: stage1.alias().to_string(),
        stage2_model: stage2
            .as_ref()
            .map(|e| e.alias().to_string())
            .unwrap_or_default(),
        stage1_results,
        stage2_results,
        stage2_error,
        meta: CascadeMeta {
            stage1_ms: s1_meta.gpu_ms,
            stage2_ms: s2_meta.gpu_ms,
            stage1_batches: s1_meta.batches,
            stage2_batches: s2_meta.batches,
            stage2_candidates: promoted_indices.len(),
            prefix_tokens: s1_meta.prefix_tokens,
            doc_tokens: s1_meta.doc_tokens,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_panic_closes_queue_and_releases_pending_receivers() {
        let scheduler = PriorityGPUScheduler::new();
        let (release, wait) = std::sync::mpsc::channel();
        let broken = scheduler.submit_callable(Priority::Interactive, move || -> Result<()> {
            wait.recv().unwrap();
            panic!("test worker failure");
        });
        let pending = scheduler.submit_callable(Priority::Background, || Ok(()));
        release.send(()).unwrap();
        assert!(broken.await.is_err());
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), pending)
                .await
                .unwrap()
                .is_err()
        );
        assert!(matches!(
            scheduler
                .submit_callable(Priority::Interactive, || Ok(()))
                .await
                .unwrap(),
            Err(MetalError::SchedulerShutdown)
        ));
    }
}
