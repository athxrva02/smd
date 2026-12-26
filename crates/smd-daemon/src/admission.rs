//! Bounded memory reservations, per-principal fair round-robin queues,
//! worker sizing, and pre-commit vs. post-commit cancellation (W06, STORAGE.md §7).

use smd_types::{ErrorKind, Limits, Result, SmdError};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Recommended default worker count per IMPLEMENTATION.md W06:
/// `min(4, available_parallelism)` with explicit override for measurement.
pub fn default_worker_count() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 4)
}

/// Configured worker count bounded by CPU and optional measurement override.
pub fn resolve_worker_count(override_workers: Option<usize>) -> usize {
    match override_workers {
        Some(n) => n.max(1),
        None => default_worker_count(),
    }
}

/// Accounted in-memory budget tracker (SMD-0.1 §10, default 512 MiB).
/// Every reservation returns an RAII `MemoryReservation` guard that releases
/// automatically on drop, error, or cancellation.
#[derive(Clone)]
pub struct MemoryAccountant {
    budget_bytes: usize,
    used_bytes: Arc<AtomicUsize>,
    peak_bytes: Arc<AtomicUsize>,
}

impl MemoryAccountant {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes: budget_bytes.max(1),
            used_bytes: Arc::new(AtomicUsize::new(0)),
            peak_bytes: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn budget_bytes(&self) -> usize {
        self.budget_bytes
    }

    pub fn used_bytes(&self) -> usize {
        self.used_bytes.load(Ordering::Acquire)
    }

    pub fn peak_bytes(&self) -> usize {
        self.peak_bytes.load(Ordering::Acquire)
    }

    /// Atomically reserve `bytes` before accepting candidate/request/parse work.
    pub fn try_reserve(&self, bytes: usize) -> Result<MemoryReservation> {
        let mut current = self.used_bytes.load(Ordering::Acquire);
        loop {
            let next = current.checked_add(bytes).ok_or_else(|| {
                SmdError::new(ErrorKind::ResourceExhausted, "memory accounting overflow")
            })?;
            if next > self.budget_bytes {
                return Err(SmdError::new(
                    ErrorKind::ResourceExhausted,
                    format!(
                        "memory budget exceeded ({next} > {} bytes); retry after backoff",
                        self.budget_bytes
                    ),
                ));
            }
            match self.used_bytes.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    let mut peak = self.peak_bytes.load(Ordering::Acquire);
                    while next > peak {
                        match self.peak_bytes.compare_exchange_weak(
                            peak,
                            next,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        ) {
                            Ok(_) => break,
                            Err(actual) => peak = actual,
                        }
                    }
                    return Ok(MemoryReservation {
                        used_bytes: Arc::clone(&self.used_bytes),
                        bytes,
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// RAII reservation guard. Dropping releases the reserved bytes back to `MemoryAccountant`.
#[derive(Debug)]
pub struct MemoryReservation {
    used_bytes: Arc<AtomicUsize>,
    bytes: usize,
}

impl MemoryReservation {
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for MemoryReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.used_bytes.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

/// Outcome of requesting cancellation on an admitted work item (SMD-0.1 §10, W06).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Cancelled before durable commit began; safe to retry or abandon.
    CancelledBeforeCommit,
    /// Durable commit had already begun; cancellation cannot roll back.
    /// Client MUST resolve outcome via its idempotency ticket.
    UncertainCommitStarted,
}

/// Shared cancellation state distinguishing pre-commit cancellation from
/// post-commit-start uncertainty.
#[derive(Clone, Default)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    commit_started: Arc<AtomicBool>,
}

impl CancelHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancellation. Once `mark_commit_started()` has transitioned the
    /// work item into durable commit, cancellation returns `UncertainCommitStarted`.
    pub fn cancel(&self) -> CancelOutcome {
        if self.commit_started.load(Ordering::Acquire) {
            return CancelOutcome::UncertainCommitStarted;
        }
        self.cancelled.store(true, Ordering::Release);
        if self.commit_started.load(Ordering::Acquire) {
            CancelOutcome::UncertainCommitStarted
        } else {
            CancelOutcome::CancelledBeforeCommit
        }
    }

    /// Transition to durable commit phase. Returns `false` if already cancelled before commit.
    pub fn mark_commit_started(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        self.commit_started.store(true, Ordering::Release);
        !self.cancelled.load(Ordering::Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire) && !self.commit_started.load(Ordering::Acquire)
    }

    pub fn is_commit_started(&self) -> bool {
        self.commit_started.load(Ordering::Acquire)
    }
}

/// One admitted work item held inside `FairAdmissionQueue`.
pub struct QueuedItem<T> {
    pub principal: String,
    pub payload: T,
    pub request_bytes: usize,
    pub reservation: MemoryReservation,
    pub cancel: CancelHandle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueStats {
    pub queued_count: usize,
    pub queued_bytes: usize,
    pub max_count: usize,
    pub max_bytes: usize,
    pub active_principals: usize,
    pub rejected_overload: usize,
    pub cancelled_before_commit: usize,
    pub admission_stopped: bool,
}

struct QueueInner<T> {
    max_count: usize,
    max_bytes: usize,
    queued_count: usize,
    queued_bytes: usize,
    per_principal: BTreeMap<String, VecDeque<QueuedItem<T>>>,
    round_robin: VecDeque<String>,
    rejected_overload: usize,
    cancelled_before_commit: usize,
    admission_stopped: bool,
}

/// Bounded count/byte queue with per-principal round-robin scheduling so a single
/// flooding caller cannot starve unrelated principals (STORAGE.md §7, W06).
pub struct FairAdmissionQueue<T> {
    memory: MemoryAccountant,
    inner: Mutex<QueueInner<T>>,
}

impl<T> FairAdmissionQueue<T> {
    pub fn from_limits(limits: &Limits, memory: MemoryAccountant) -> Self {
        Self::new(limits.queued_commits, limits.queued_request_bytes, memory)
    }

    pub fn new(max_count: usize, max_bytes: usize, memory: MemoryAccountant) -> Self {
        Self {
            memory,
            inner: Mutex::new(QueueInner {
                max_count: max_count.max(1),
                max_bytes: max_bytes.max(1),
                queued_count: 0,
                queued_bytes: 0,
                per_principal: BTreeMap::new(),
                round_robin: VecDeque::new(),
                rejected_overload: 0,
                cancelled_before_commit: 0,
                admission_stopped: false,
            }),
        }
    }

    /// Stop admitting new work (step 1 of graceful shutdown). Existing queued items
    /// can still be drained or cancelled explicitly.
    pub fn stop_admission(&self) {
        self.inner.lock().expect("queue lock").admission_stopped = true;
    }

    /// Resume admission (e.g., after recovery or backpressure clears).
    pub fn resume_admission(&self) {
        self.inner.lock().expect("queue lock").admission_stopped = false;
    }

    /// Admit one work item after reserving `request_bytes + extra_candidate_bytes`
    /// from `MemoryAccountant` and checking both count and byte queue caps.
    pub fn enqueue(
        &self,
        principal: impl Into<String>,
        payload: T,
        request_bytes: usize,
        extra_candidate_bytes: usize,
    ) -> Result<CancelHandle> {
        let principal = principal.into();
        let total_mem = request_bytes.saturating_add(extra_candidate_bytes);

        let mut inner = self.inner.lock().expect("queue lock");
        // Reap any already-cancelled items at queue heads first so cancelled work
        // immediately frees queue capacity and memory reservations.
        reap_cancelled(&mut inner);

        if inner.admission_stopped {
            return Err(SmdError::new(
                ErrorKind::Busy,
                "authority is shutting down or has halted admission",
            ));
        }
        if inner.queued_count >= inner.max_count
            || inner.queued_bytes.saturating_add(request_bytes) > inner.max_bytes
        {
            inner.rejected_overload = inner.rejected_overload.saturating_add(1);
            return Err(SmdError::new(
                ErrorKind::Busy,
                "commit admission queue capacity reached; retry with backoff",
            ));
        }

        let reservation = self.memory.try_reserve(total_mem)?;
        let cancel = CancelHandle::new();
        let is_new_principal = !inner.per_principal.contains_key(&principal);
        inner
            .per_principal
            .entry(principal.clone())
            .or_default()
            .push_back(QueuedItem {
                principal: principal.clone(),
                payload,
                request_bytes,
                reservation,
                cancel: cancel.clone(),
            });
        if is_new_principal {
            inner.round_robin.push_back(principal);
        }
        inner.queued_count += 1;
        inner.queued_bytes = inner.queued_bytes.saturating_add(request_bytes);
        Ok(cancel)
    }

    /// Dequeue the next non-cancelled item using per-principal round-robin fairness.
    /// Cancelled items are skipped and dropped immediately, releasing their memory reservations.
    pub fn pop_next(&self) -> Option<QueuedItem<T>> {
        let mut guard = self.inner.lock().expect("queue lock");
        let QueueInner {
            per_principal,
            round_robin,
            queued_count,
            queued_bytes,
            cancelled_before_commit,
            ..
        } = &mut *guard;
        while let Some(principal) = round_robin.pop_front() {
            let mut next_item = None;
            let mut empty_after = false;
            if let Some(queue) = per_principal.get_mut(&principal) {
                while let Some(item) = queue.pop_front() {
                    *queued_count = queued_count.saturating_sub(1);
                    *queued_bytes = queued_bytes.saturating_sub(item.request_bytes);
                    if item.cancel.is_cancelled() {
                        *cancelled_before_commit = cancelled_before_commit.saturating_add(1);
                        drop(item); // Explicitly releases MemoryReservation!
                        continue;
                    }
                    next_item = Some(item);
                    break;
                }
                empty_after = queue.is_empty();
            }
            if empty_after {
                per_principal.remove(&principal);
            } else {
                round_robin.push_back(principal);
            }
            if next_item.is_some() {
                return next_item;
            }
        }
        None
    }

    /// Reap all cancelled items across all principals to immediately release
    /// their queue slots and `MemoryReservation`s.
    pub fn reap_all_cancelled(&self) -> usize {
        let mut inner = self.inner.lock().expect("queue lock");
        reap_cancelled(&mut inner)
    }

    /// Drain all remaining queued items (e.g., during shutdown after admission stops).
    pub fn drain_all(&self) -> Vec<QueuedItem<T>> {
        let mut drained = Vec::new();
        while let Some(item) = self.pop_next() {
            drained.push(item);
        }
        drained
    }

    pub fn stats(&self) -> QueueStats {
        let inner = self.inner.lock().expect("queue lock");
        QueueStats {
            queued_count: inner.queued_count,
            queued_bytes: inner.queued_bytes,
            max_count: inner.max_count,
            max_bytes: inner.max_bytes,
            active_principals: inner.per_principal.len(),
            rejected_overload: inner.rejected_overload,
            cancelled_before_commit: inner.cancelled_before_commit,
            admission_stopped: inner.admission_stopped,
        }
    }
}

fn reap_cancelled<T>(inner: &mut QueueInner<T>) -> usize {
    let mut reaped = 0usize;
    let mut empty_principals = Vec::new();
    for (principal, queue) in &mut inner.per_principal {
        let mut i = 0;
        while i < queue.len() {
            if queue[i].cancel.is_cancelled() {
                let removed = queue.remove(i).unwrap();
                inner.queued_count = inner.queued_count.saturating_sub(1);
                inner.queued_bytes = inner.queued_bytes.saturating_sub(removed.request_bytes);
                inner.cancelled_before_commit = inner.cancelled_before_commit.saturating_add(1);
                reaped += 1;
                drop(removed);
            } else {
                i += 1;
            }
        }
        if queue.is_empty() {
            empty_principals.push(principal.clone());
        }
    }
    for p in empty_principals {
        inner.per_principal.remove(&p);
        inner.round_robin.retain(|x| x != &p);
    }
    reaped
}
