use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use tokio::sync::Notify;

struct Waiter {
    id: u64,
    notify: Arc<Notify>,
}

struct GateState {
    active: bool,
    next_id: u64,
    waiters: VecDeque<Waiter>,
}

/// Single-slot inference gate with bounded FIFO waiting and interactive query priority.
///
/// Exact concurrency semantics matching MemStation's local extractor contract:
/// - Only one inference executes at a time (`active`).
/// - When busy, callers wait up to their caller-specific `timeout`, capped at `max_waiters`.
/// - Interactive queries (`priority = true`) enqueue ahead of waiting background source batches.
/// - Non-zero waiting queues prevent newly arriving immediate callers (`timeout == 0`) from
///   barging ahead of queued waiters.
/// - Dropping an in-flight async acquisition future immediately removes the waiter and wakes
///   the next eligible waiter, ensuring disconnected clients never leak capacity or trigger inference.
pub struct InferenceGate {
    state: Mutex<GateState>,
    condvar: Condvar,
    max_waiters: usize,
}

/// RAII permit representing exclusive ownership of the single inference slot.
///
/// Releases the gate automatically when dropped.
pub struct GatePermit {
    gate: Arc<InferenceGate>,
}

impl Drop for GatePermit {
    fn drop(&mut self) {
        self.gate.release();
    }
}

struct WaiterGuard<'a> {
    gate: &'a InferenceGate,
    id: u64,
    admitted: bool,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.admitted {
            self.gate.cancel_waiter(self.id);
        }
    }
}

impl InferenceGate {
    /// Creates a new gate permitting at most `max_waiters` queued waiters.
    pub fn new(max_waiters: usize) -> Self {
        Self {
            state: Mutex::new(GateState {
                active: false,
                next_id: 1,
                waiters: VecDeque::with_capacity(max_waiters),
            }),
            condvar: Condvar::new(),
            max_waiters,
        }
    }

    /// Returns the configured maximum queue capacity.
    pub fn max_waiters(&self) -> usize {
        self.max_waiters
    }

    /// Returns `true` if the inference slot is currently occupied.
    pub fn is_active(&self) -> bool {
        self.state.lock().active
    }

    /// Returns the current number of queued waiters.
    pub fn waiters_len(&self) -> usize {
        self.state.lock().waiters.len()
    }

    /// Blocks until `predicate(active, waiters_len)` becomes true or `timeout` elapses.
    ///
    /// Primarily useful for deterministic coordination in concurrency tests.
    pub fn wait_for_state(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(bool, usize) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock();
        while !predicate(state.active, state.waiters.len()) {
            if self.condvar.wait_until(&mut state, deadline).timed_out() {
                return predicate(state.active, state.waiters.len());
            }
        }
        true
    }

    /// Synchronously attempts to acquire the single inference slot.
    ///
    /// Callers MUST pair every `true` return with a corresponding [`Self::release`] call
    /// (or use [`Self::acquire_permit_sync`]).
    pub fn acquire(&self, timeout: Duration, priority: bool) -> bool {
        let mut state = self.state.lock();
        if !state.active && state.waiters.is_empty() {
            state.active = true;
            self.condvar.notify_all();
            return true;
        }
        if timeout.is_zero() || state.waiters.len() >= self.max_waiters {
            return false;
        }

        let id = state.next_id;
        state.next_id += 1;
        let waiter = Waiter {
            id,
            notify: Arc::new(Notify::new()),
        };
        if priority {
            state.waiters.push_front(waiter);
        } else {
            state.waiters.push_back(waiter);
        }
        self.condvar.notify_all();

        let deadline = Instant::now() + timeout;
        while state.active || state.waiters.front().map(|w| w.id) != Some(id) {
            if self.condvar.wait_until(&mut state, deadline).timed_out() {
                if !state.active && state.waiters.front().map(|w| w.id) == Some(id) {
                    break;
                }
                Self::remove_waiter_locked(&mut state, id, &self.condvar);
                return false;
            }
        }

        state.waiters.pop_front();
        state.active = true;
        self.condvar.notify_all();
        true
    }

    /// Synchronously acquires an RAII [`GatePermit`].
    pub fn acquire_permit_sync(
        self: &Arc<Self>,
        timeout: Duration,
        priority: bool,
    ) -> Option<GatePermit> {
        if self.acquire(timeout, priority) {
            Some(GatePermit {
                gate: Arc::clone(self),
            })
        } else {
            None
        }
    }

    /// Asynchronously acquires an RAII [`GatePermit`], cancelling cleanly if the future is dropped.
    pub async fn acquire_async(
        self: &Arc<Self>,
        timeout: Duration,
        priority: bool,
    ) -> Option<GatePermit> {
        let (id, notify) = {
            let mut state = self.state.lock();
            if !state.active && state.waiters.is_empty() {
                state.active = true;
                self.condvar.notify_all();
                return Some(GatePermit {
                    gate: Arc::clone(self),
                });
            }
            if timeout.is_zero() || state.waiters.len() >= self.max_waiters {
                return None;
            }
            let id = state.next_id;
            state.next_id += 1;
            let notify = Arc::new(Notify::new());
            let waiter = Waiter {
                id,
                notify: Arc::clone(&notify),
            };
            if priority {
                state.waiters.push_front(waiter);
            } else {
                state.waiters.push_back(waiter);
            }
            self.condvar.notify_all();
            (id, notify)
        };

        let mut guard = WaiterGuard {
            gate: self.as_ref(),
            id,
            admitted: false,
        };
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let notified = notify.notified();
            tokio::pin!(notified);
            {
                let mut state = self.state.lock();
                if !state.active && state.waiters.front().map(|w| w.id) == Some(id) {
                    state.waiters.pop_front();
                    state.active = true;
                    guard.admitted = true;
                    self.condvar.notify_all();
                    return Some(GatePermit {
                        gate: Arc::clone(self),
                    });
                }
                // Register interest while holding the lock so no wakeup can be lost.
                notified.as_mut().enable();
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                // WaiterGuard::drop removes our waiter and wakes the next waiter if needed.
                return None;
            }
        }
    }

    /// Releases the single inference slot and wakes the next eligible waiter.
    pub fn release(&self) {
        let mut state = self.state.lock();
        state.active = false;
        if let Some(front) = state.waiters.front() {
            front.notify.notify_one();
        }
        self.condvar.notify_all();
    }

    fn cancel_waiter(&self, id: u64) {
        let mut state = self.state.lock();
        Self::remove_waiter_locked(&mut state, id, &self.condvar);
    }

    fn remove_waiter_locked(state: &mut GateState, id: u64, condvar: &Condvar) {
        if let Some(pos) = state.waiters.iter().position(|w| w.id == id) {
            state.waiters.remove(pos);
            if !state.active
                && let Some(front) = state.waiters.front()
            {
                front.notify.notify_one();
            }
            condvar.notify_all();
        }
    }
}
