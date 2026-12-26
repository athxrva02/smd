//! Durable SQLite storage backend for SMD (W04).
//!
//! Provides versioned checksummed schema migrations, content-addressed source
//! object storage integrated with `smd-text`, HMAC-SHA-256 proposal and commit
//! tickets with clock-regression clamping, atomic commit-batch transactions,
//! checkpoint persistence and splice/delta replay, SQLite online backups and
//! epoch-aware restores, integrity diagnostics, deterministic failpoints, and
//! mark/sweep object garbage collection.
//!
//! Also preserves `SqliteProbe` for standalone startup configuration diagnostics.

pub mod crypto;
pub mod error;
pub mod fault;
pub mod probe;
mod replay;
pub mod schema;
pub mod store;
pub mod tickets;
pub mod types;

pub use error::{StoreError, StoreResult};
pub use fault::{Failpoint, FaultInjector, FaultMode};
pub use probe::{MIN_SQLITE_VERSION_NUMBER, SqliteProbe, SqliteSettings};
pub use schema::CURRENT_SCHEMA_VERSION;
pub use store::{
    DEFAULT_ATTEMPT_RETENTION_MS, DEFAULT_PROPOSAL_RETENTION_MS, DurableStore, SqliteStore,
    StoreConfig, compute_workspace_root, empty_workspace_root,
};
pub use tickets::{TICKET_VERSION, TicketClaims, TicketKind};
pub use types::{
    AttemptRecord, BackupReport, ByteRange, ByteSplice, CHECKPOINT_FORMAT_VERSION,
    COMMIT_ENVELOPE_VERSION, CheckpointBlockEntry, CheckpointRecord, CommitEntry,
    CommitEntryOutcome, CommitEnvelope, CommitRecord, CommitTicketInput, DerivedRecord,
    DocumentCheckpointPayload, DocumentCommitSummary, DocumentVersionRecord, FileObservationRecord,
    GcReport, IdentityDelta, IdentityDeltaAction, IdentityRecord, IndexStateRecord,
    IntegrityReport, PROPOSAL_FORMAT_VERSION, PinRecord, PinTarget, ProjectionIntentRecord,
    ProjectionStatus, ProposalRecord, ProposalStatus, ProposalTicketInput, ReplayedBlock,
    ReplayedDocumentState, RestoreOptions, RetainProposalOutcome, RetainProposalRequest,
    WalCheckpointReport, WorkspaceHeader,
};
