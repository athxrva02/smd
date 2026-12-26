//! Local SMD workspace authority daemon primitives (W06).
//!
//! Provides the exclusive advisory `.smd/authority.lock` owner lock, bounded
//! memory reservations, per-principal fair round-robin admission queues with
//! pre-/post-commit cancellation semantics, bounded worker sizing, WAL and
//! cache maintenance, asynchronous bounded reclamation, and observable health
//! metrics.

pub mod admission;
pub mod health;
pub mod lock;

pub use admission::{
    CancelHandle, CancelOutcome, FairAdmissionQueue, MemoryAccountant, MemoryReservation,
    QueueStats, QueuedItem, default_worker_count, resolve_worker_count,
};
pub use health::{
    AsyncReclaimer, DEFAULT_RECLAIMER_CAPACITY, DEFAULT_RECLAIMER_THROTTLE_WATERMARK,
    DEFAULT_WAL_CHECKPOINT_TRIGGER_BYTES, DEFAULT_WAL_HARD_LIMIT_BYTES,
    DEFAULT_WAL_SOFT_LIMIT_BYTES, HealthReport, HealthState, MaintenanceConfig,
    MaintenanceCoordinator, MaintenanceTickReport, wal_file_size,
};
pub use lock::{AuthorityLock, LockOwnerMetadata, WorkspacePaths};
