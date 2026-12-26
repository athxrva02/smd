//! Daemon health states, WAL maintenance thresholds, bounded asynchronous
//! object reclamation, and unpinned cache eviction (STORAGE.md §§1, 5, W06).

use crate::admission::{MemoryAccountant, QueueStats};
use serde::{Deserialize, Serialize};
use smd_core::DurableEngine;
use smd_store::WalCheckpointReport;
use smd_types::{ErrorKind, Result, SmdError};
use std::any::Any;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

pub const DEFAULT_WAL_CHECKPOINT_TRIGGER_BYTES: u64 = 16 * 1024 * 1024; // 16 MiB
pub const DEFAULT_WAL_SOFT_LIMIT_BYTES: u64 = 256 * 1024 * 1024; // 256 MiB
pub const DEFAULT_WAL_HARD_LIMIT_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB
pub const DEFAULT_RECLAIMER_CAPACITY: usize = 1024;
pub const DEFAULT_RECLAIMER_THROTTLE_WATERMARK: usize = 768;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthState {
    Healthy,
    Degraded,
    RecoveryRequired,
    ShuttingDown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceConfig {
    pub wal_checkpoint_trigger_bytes: u64,
    pub wal_soft_limit_bytes: u64,
    pub wal_hard_limit_bytes: u64,
    pub resident_cache_budget_bytes: usize,
    pub max_evictions_per_tick: usize,
    pub reclaimer_capacity: usize,
    pub reclaimer_throttle_watermark: usize,
}

impl Default for MaintenanceConfig {
    fn default() -> Self {
        Self {
            wal_checkpoint_trigger_bytes: DEFAULT_WAL_CHECKPOINT_TRIGGER_BYTES,
            wal_soft_limit_bytes: DEFAULT_WAL_SOFT_LIMIT_BYTES,
            wal_hard_limit_bytes: DEFAULT_WAL_HARD_LIMIT_BYTES,
            resident_cache_budget_bytes: 256 * 1024 * 1024,
            max_evictions_per_tick: 64,
            reclaimer_capacity: DEFAULT_RECLAIMER_CAPACITY,
            reclaimer_throttle_watermark: DEFAULT_RECLAIMER_THROTTLE_WATERMARK,
        }
    }
}

/// Asynchronous bounded drop queue to keep large snapshot/tree destructor pauses
/// off the commit and read critical paths (STORAGE.md §5, W06).
pub struct AsyncReclaimer {
    tx: Mutex<Option<mpsc::SyncSender<Box<dyn Any + Send>>>>,
    pending: Arc<AtomicUsize>,
    reclaimed_total: Arc<AtomicUsize>,
    throttle_watermark: usize,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AsyncReclaimer {
    pub fn start(capacity: usize, throttle_watermark: usize) -> Self {
        let cap = capacity.max(1);
        let watermark = throttle_watermark.clamp(1, cap);
        let (tx, rx) = mpsc::sync_channel::<Box<dyn Any + Send>>(cap);
        let pending = Arc::new(AtomicUsize::new(0));
        let reclaimed_total = Arc::new(AtomicUsize::new(0));

        let worker_pending = Arc::clone(&pending);
        let worker_reclaimed = Arc::clone(&reclaimed_total);
        let handle = thread::Builder::new()
            .name("smd-reclaimer".into())
            .spawn(move || {
                while let Ok(item) = rx.recv() {
                    drop(item);
                    worker_pending.fetch_sub(1, Ordering::AcqRel);
                    worker_reclaimed.fetch_add(1, Ordering::Relaxed);
                }
            })
            .expect("spawn smd-reclaimer thread");

        Self {
            tx: Mutex::new(Some(tx)),
            pending,
            reclaimed_total,
            throttle_watermark: watermark,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Enqueue a value for off-thread drop. If the bounded channel is full,
    /// drops synchronously as a safety fallback and keeps backpressure visible.
    pub fn defer_drop<T: Send + 'static>(&self, value: T) {
        let boxed: Box<dyn Any + Send> = Box::new(value);
        let guard = self.tx.lock().expect("reclaimer tx lock");
        if let Some(ref tx) = *guard {
            self.pending.fetch_add(1, Ordering::AcqRel);
            match tx.try_send(boxed) {
                Ok(()) => return,
                Err(mpsc::TrySendError::Full(item))
                | Err(mpsc::TrySendError::Disconnected(item)) => {
                    self.pending.fetch_sub(1, Ordering::AcqRel);
                    drop(item);
                    self.reclaimed_total.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
        drop(boxed);
        self.reclaimed_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    pub fn reclaimed_total(&self) -> usize {
        self.reclaimed_total.load(Ordering::Relaxed)
    }

    /// True when deferred reclamation has fallen behind its watermark and admission
    /// should throttle (STORAGE.md §5).
    pub fn is_backpressured(&self) -> bool {
        self.pending() >= self.throttle_watermark
    }

    /// Close channel and wait for all queued drops to finish cleanly.
    pub fn shutdown(&self) {
        drop(self.tx.lock().expect("reclaimer tx lock").take());
        if let Some(handle) = self.worker.lock().expect("reclaimer worker lock").take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AsyncReclaimer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceTickReport {
    pub expired_contexts_evicted: usize,
    pub resident_docs_evicted: usize,
    pub wal_bytes_before: u64,
    pub wal_bytes_after: u64,
    pub wal_checkpoint_ran: bool,
    pub wal_checkpoint_busy: bool,
    pub wal_hard_backpressure: bool,
    pub degraded_reasons: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    pub state: HealthState,
    pub admission_allowed: bool,
    pub degraded_reasons: Vec<String>,
    pub head_sequence: u64,
    pub active_contexts: usize,
    pub resident_documents: usize,
    pub resident_bytes_estimate: usize,
    pub accounted_memory_bytes: usize,
    pub memory_budget_bytes: usize,
    pub memory_peak_bytes: usize,
    pub queued_commits: usize,
    pub queued_request_bytes: usize,
    pub active_principals: usize,
    pub rejected_overload_total: usize,
    pub wal_bytes: u64,
    pub reclaimer_pending: usize,
    pub reclaimer_total: usize,
}

/// Evaluates WAL size, expired contexts, resident document cache pressure, and
/// reclaimer lag to drive health/backpressure state (STORAGE.md §1, W06).
pub struct MaintenanceCoordinator {
    config: MaintenanceConfig,
    reclaimer: AsyncReclaimer,
    shutting_down: AtomicBool,
    wal_hard_backpressure: AtomicBool,
    last_degraded_reasons: Mutex<Vec<String>>,
}

impl MaintenanceCoordinator {
    pub fn new(config: MaintenanceConfig) -> Self {
        let reclaimer = AsyncReclaimer::start(
            config.reclaimer_capacity,
            config.reclaimer_throttle_watermark,
        );
        Self {
            config,
            reclaimer,
            shutting_down: AtomicBool::new(false),
            wal_hard_backpressure: AtomicBool::new(false),
            last_degraded_reasons: Mutex::new(Vec::new()),
        }
    }

    pub fn reclaimer(&self) -> &AsyncReclaimer {
        &self.reclaimer
    }

    pub fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Check whether write admission is currently allowed under health, WAL, and
    /// reclamation backpressure limits.
    pub fn check_write_admission(&self, engine: &DurableEngine) -> Result<()> {
        if self.is_shutting_down() {
            return Err(SmdError::new(
                ErrorKind::Busy,
                "authority is shutting down; new mutations are not admitted",
            ));
        }
        if engine.is_admission_halted() {
            return Err(SmdError::new(
                ErrorKind::RecoveryRequired,
                "authority requires recovery before admitting writes",
            ));
        }
        if self.wal_hard_backpressure.load(Ordering::Acquire) {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "WAL size exceeded hard backpressure limit; retry after checkpoint completes",
            ));
        }
        if self.reclaimer.is_backpressured() {
            return Err(SmdError::new(
                ErrorKind::Busy,
                "asynchronous snapshot reclamation backpressured; retry after backoff",
            ));
        }
        Ok(())
    }

    /// Run one bounded maintenance pass: expire stale contexts, evict unpinned
    /// resident documents if over budget, run a passive WAL checkpoint when WAL
    /// exceeds the trigger threshold, and refresh degraded/backpressure flags.
    pub fn run_tick(&self, engine: &DurableEngine) -> Result<MaintenanceTickReport> {
        let expired_contexts_evicted = engine.evict_expired_contexts();

        let mut resident_docs_evicted = 0usize;
        if engine.estimated_resident_bytes() > self.config.resident_cache_budget_bytes {
            let docs = engine.take_evictable_documents(self.config.max_evictions_per_tick);
            resident_docs_evicted = docs.len();
            for doc in docs {
                self.reclaimer.defer_drop(doc);
            }
        }

        let db_path = engine.db_path();
        let wal_bytes_before = wal_file_size(&db_path);
        let mut wal_checkpoint_ran = false;
        let mut wal_checkpoint_busy = false;
        if wal_bytes_before >= self.config.wal_checkpoint_trigger_bytes {
            wal_checkpoint_ran = true;
            let report: WalCheckpointReport = engine.wal_checkpoint_passive()?;
            wal_checkpoint_busy = report.busy;
        }
        let wal_bytes_after = wal_file_size(&db_path);

        let mut degraded_reasons = Vec::new();
        let hard_bp = wal_bytes_after >= self.config.wal_hard_limit_bytes;
        self.wal_hard_backpressure.store(hard_bp, Ordering::Release);
        if hard_bp {
            degraded_reasons.push(format!(
                "WAL size ({wal_bytes_after} bytes) reached hard limit ({})",
                self.config.wal_hard_limit_bytes
            ));
        } else if wal_bytes_after >= self.config.wal_soft_limit_bytes {
            degraded_reasons.push(format!(
                "WAL size ({wal_bytes_after} bytes) exceeded soft limit ({})",
                self.config.wal_soft_limit_bytes
            ));
        }
        if wal_checkpoint_busy {
            degraded_reasons.push("passive WAL checkpoint encountered busy readers".into());
        }
        if self.reclaimer.is_backpressured() {
            degraded_reasons.push(format!(
                "reclaimer backlog ({}) reached throttle watermark ({})",
                self.reclaimer.pending(),
                self.config.reclaimer_throttle_watermark
            ));
        }

        *self
            .last_degraded_reasons
            .lock()
            .expect("degraded reasons lock") = degraded_reasons.clone();

        Ok(MaintenanceTickReport {
            expired_contexts_evicted,
            resident_docs_evicted,
            wal_bytes_before,
            wal_bytes_after,
            wal_checkpoint_ran,
            wal_checkpoint_busy,
            wal_hard_backpressure: hard_bp,
            degraded_reasons,
        })
    }

    /// Snapshot current observable health and metrics for `smd.health`.
    pub fn health_report(
        &self,
        engine: &DurableEngine,
        memory: &MemoryAccountant,
        queue_stats: QueueStats,
    ) -> HealthReport {
        let wal_bytes = wal_file_size(&engine.db_path());
        let catalog_stats = engine.catalog_stats();
        let head_sequence = engine
            .workspace_header()
            .map(|h| h.head_sequence.get())
            .unwrap_or(0);
        let mut degraded_reasons = self
            .last_degraded_reasons
            .lock()
            .expect("degraded reasons lock")
            .clone();

        let state = if self.is_shutting_down() {
            HealthState::ShuttingDown
        } else if engine.is_admission_halted() {
            degraded_reasons.push("durable commit requires recovery before publication".into());
            HealthState::RecoveryRequired
        } else if !degraded_reasons.is_empty()
            || wal_bytes >= self.config.wal_soft_limit_bytes
            || self.reclaimer.is_backpressured()
        {
            HealthState::Degraded
        } else {
            HealthState::Healthy
        };

        let admission_allowed = !self.is_shutting_down()
            && !engine.is_admission_halted()
            && !queue_stats.admission_stopped
            && !self.wal_hard_backpressure.load(Ordering::Acquire)
            && !self.reclaimer.is_backpressured();

        HealthReport {
            state,
            admission_allowed,
            degraded_reasons,
            head_sequence,
            active_contexts: engine.active_context_count(),
            resident_documents: catalog_stats.resident_documents,
            resident_bytes_estimate: engine.estimated_resident_bytes(),
            accounted_memory_bytes: memory.used_bytes(),
            memory_budget_bytes: memory.budget_bytes(),
            memory_peak_bytes: memory.peak_bytes(),
            queued_commits: queue_stats.queued_count,
            queued_request_bytes: queue_stats.queued_bytes,
            active_principals: queue_stats.active_principals,
            rejected_overload_total: queue_stats.rejected_overload,
            wal_bytes,
            reclaimer_pending: self.reclaimer.pending(),
            reclaimer_total: self.reclaimer.reclaimed_total(),
        }
    }

    pub fn shutdown(&self) {
        self.mark_shutting_down();
        self.reclaimer.shutdown();
    }
}

/// Measure SQLite's companion `-wal` file size in bytes (0 if absent).
pub fn wal_file_size(db_path: &Path) -> u64 {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    fs::metadata(Path::new(&wal_os))
        .map(|m| m.len())
        .unwrap_or(0)
}
