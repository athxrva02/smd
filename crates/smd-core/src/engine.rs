//! Durable atomic SMD mutation engine and single commit coordinator (W05, STORAGE.md §7).
//!
//! Combines `SnapshotCatalog` (lock-free `ArcSwap<WorkspaceSnapshot>` reads),
//! `ContextManager` (leases, quotas, `CONTEXT_BUSY`, frozen read sets),
//! `PrepareMutation` (lock-free preparation outside the writer lock),
//! `SqliteStore` (W04 atomic persistence, HMAC tickets, checkpoints), and
//! `EventLog` (post-acceptance invalidation events).

use crate::context::{
    BlockReadResult, ContextLease, ContextManager, OutlineReadResult, RangeReadResult,
    SectionReadResult,
};
use crate::events::{EventCursor, EventLog, EventPage, InvalidationEvent};
use crate::operation::{Operation, ProposalRequest};
use crate::prepare::{
    PreparedMutation, finalize_document_change, prepare_mutation, revalidate_predicates,
};
use crate::scope::{DependencyKey, ScopeDescriptor, ScopeHandle, ScopeSelector};
use crate::snapshot::{CatalogStats, LoadedDocument, SnapshotCatalog, WorkspaceSnapshot};
use crate::{Clock, CommitStatus, IdSource, RandomIds, SystemClock};
use serde::{Deserialize, Serialize};
use smd_store::crypto::{DOMAIN_PROPOSAL_DIGEST, DOMAIN_REQUEST_DIGEST, bounded_canonical_digest};
use smd_store::{
    COMMIT_ENVELOPE_VERSION, CommitEntry, CommitEntryOutcome, CommitEnvelope, CommitTicketInput,
    DEFAULT_ATTEMPT_RETENTION_MS, DEFAULT_PROPOSAL_RETENTION_MS, DocumentCommitSummary,
    DurableStore, ProjectionIntentRecord, ProjectionStatus, ProposalStatus, ProposalTicketInput,
    RetainProposalRequest, SqliteStore, StoreConfig, StoreError, compute_workspace_root,
};
use smd_text::objects::ObjectId;
use smd_types::{
    BlockId, ContextId, DocumentId, ErrorKind, Limits, ProposalId, Result, Revision, Sequence,
    SmdError, Snapshot, TransactionId, WorkspaceId,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

fn map_store_error(err: StoreError) -> SmdError {
    SmdError::new(err.error_kind(), err.to_string())
}

/// Deterministic crash/error simulation boundaries in the commit pipeline (W05).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EngineFailpoint {
    BeforePersist,
    AfterPersistBeforePublish,
    AfterPublishBeforeResponse,
}

#[derive(Clone, Default)]
pub struct EngineFaultInjector {
    armed: Arc<Mutex<BTreeSet<EngineFailpoint>>>,
}

impl EngineFaultInjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn arm_once(&self, point: EngineFailpoint) {
        self.armed.lock().expect("engine faults lock").insert(point);
    }

    pub fn clear_all(&self) {
        self.armed.lock().expect("engine faults lock").clear();
    }

    fn take(&self, point: EngineFailpoint) -> bool {
        self.armed
            .lock()
            .expect("engine faults lock")
            .remove(&point)
    }
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub limits: Limits,
    pub proposal_ttl_ms: u64,
    pub commit_ticket_ttl_ms: u64,
    pub attempt_ttl_ms: u64,
    pub max_reprepares: usize,
    pub checkpoint_every: u64,
    pub max_events: usize,
    pub store_config: StoreConfig,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            proposal_ttl_ms: DEFAULT_PROPOSAL_RETENTION_MS,
            commit_ticket_ttl_ms: DEFAULT_PROPOSAL_RETENTION_MS,
            attempt_ttl_ms: DEFAULT_ATTEMPT_RETENTION_MS,
            max_reprepares: 2,
            checkpoint_every: 1,
            max_events: EventLog::DEFAULT_MAX_EVENTS,
            store_config: StoreConfig::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableProposalReceipt {
    pub proposal_id: ProposalId,
    pub commit_ticket: String,
    pub base_snapshot: Snapshot,
    pub read_set_generation: u64,
    pub replayed: bool,
    pub durable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableCommitOutcome {
    pub status: CommitStatus,
    pub transaction_id: Option<TransactionId>,
    pub snapshot: Snapshot,
    pub changed_documents: Vec<DocumentId>,
    pub created_documents: Vec<DocumentId>,
    pub deleted_documents: Vec<DocumentId>,
    pub replayed: bool,
    pub durable: bool,
    pub reprepares: usize,
}

/// Stored terminal outcome serialized inside SQLite `attempts.terminal_result`.
#[derive(Clone, Debug, Serialize, Deserialize)]
enum StoredCommitResult {
    Ok(DurableCommitOutcome),
    Err(SmdError),
}

/// Serialized proposal payload persisted inside `proposals.operations_json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredProposalOperations {
    operations: Vec<Operation>,
    #[serde(default)]
    read_set_generation: u64,
}

/// Serialized frozen read dependencies persisted inside `proposals.frozen_reads_json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredFrozenReads {
    dependencies: Vec<(DependencyKey, Revision)>,
}

/// Thread-safe read-through adapter so lock-free preparation can lazily load cold
/// objects from `SqliteStore` without holding the commit coordinator lock.
struct LockedStoreView<'a>(&'a Mutex<SqliteStore>);

impl DurableStore for LockedStoreView<'_> {
    fn header(&self) -> smd_store::StoreResult<smd_store::WorkspaceHeader> {
        self.0.lock().expect("store lock").header()
    }
    fn issue_proposal_ticket(
        &mut self,
        principal: &str,
        context_id: ContextId,
        now_ms: u64,
        ttl_ms: u64,
    ) -> smd_store::StoreResult<(String, bool)> {
        self.0
            .lock()
            .expect("store lock")
            .issue_proposal_ticket(principal, context_id, now_ms, ttl_ms)
    }
    fn issue_commit_ticket(
        &mut self,
        principal: &str,
        proposal_id: ProposalId,
        now_ms: u64,
        ttl_ms: u64,
    ) -> smd_store::StoreResult<(String, bool)> {
        self.0.lock().expect("store lock").issue_commit_ticket(
            principal,
            proposal_id,
            now_ms,
            ttl_ms,
        )
    }
    fn put_objects(
        &mut self,
        objects: &BTreeMap<ObjectId, smd_text::objects::Object>,
    ) -> smd_store::StoreResult<()> {
        self.0.lock().expect("store lock").put_objects(objects)
    }
    fn get_object(
        &self,
        id: ObjectId,
    ) -> smd_store::StoreResult<Option<smd_text::objects::Object>> {
        self.0.lock().expect("store lock").get_object(id)
    }
    fn load_source_buffer(&self, root: ObjectId) -> smd_store::StoreResult<smd_text::SourceBuffer> {
        self.0.lock().expect("store lock").load_source_buffer(root)
    }
    fn retain_proposal(
        &mut self,
        request: RetainProposalRequest,
    ) -> smd_store::StoreResult<smd_store::RetainProposalOutcome> {
        self.0.lock().expect("store lock").retain_proposal(request)
    }
    fn get_proposal(
        &self,
        proposal_id: ProposalId,
    ) -> smd_store::StoreResult<Option<smd_store::ProposalRecord>> {
        self.0.lock().expect("store lock").get_proposal(proposal_id)
    }
    fn update_proposal_status(
        &mut self,
        proposal_id: ProposalId,
        expected_metadata_revision: u64,
        new_status: ProposalStatus,
    ) -> smd_store::StoreResult<smd_store::ProposalRecord> {
        self.0.lock().expect("store lock").update_proposal_status(
            proposal_id,
            expected_metadata_revision,
            new_status,
        )
    }
    fn record_terminal_attempt(
        &mut self,
        principal: &str,
        proposal_id: ProposalId,
        commit_ticket: &str,
        request_digest: [u8; 32],
        new_proposal_status: ProposalStatus,
        terminal_result: Vec<u8>,
        now_ms: u64,
        attempt_ttl_ms: u64,
    ) -> smd_store::StoreResult<(Vec<u8>, bool)> {
        self.0.lock().expect("store lock").record_terminal_attempt(
            principal,
            proposal_id,
            commit_ticket,
            request_digest,
            new_proposal_status,
            terminal_result,
            now_ms,
            attempt_ttl_ms,
        )
    }
    fn lookup_attempt(
        &self,
        kind: smd_store::TicketKind,
        nonce: [u8; 16],
    ) -> smd_store::StoreResult<Option<smd_store::AttemptRecord>> {
        self.0
            .lock()
            .expect("store lock")
            .lookup_attempt(kind, nonce)
    }
    fn commit_batch(
        &mut self,
        entries: Vec<CommitEntry>,
    ) -> smd_store::StoreResult<Vec<CommitEntryOutcome>> {
        self.0.lock().expect("store lock").commit_batch(entries)
    }
    fn get_commit(
        &self,
        sequence: Sequence,
    ) -> smd_store::StoreResult<Option<smd_store::CommitRecord>> {
        self.0.lock().expect("store lock").get_commit(sequence)
    }
    fn get_document_current(
        &self,
        document_id: DocumentId,
    ) -> smd_store::StoreResult<Option<smd_store::DocumentVersionRecord>> {
        self.0
            .lock()
            .expect("store lock")
            .get_document_current(document_id)
    }
    fn list_documents_current(
        &self,
        include_deleted: bool,
    ) -> smd_store::StoreResult<Vec<smd_store::DocumentVersionRecord>> {
        self.0
            .lock()
            .expect("store lock")
            .list_documents_current(include_deleted)
    }
    fn get_document_at(
        &self,
        document_id: DocumentId,
        sequence: Sequence,
    ) -> smd_store::StoreResult<Option<smd_store::DocumentVersionRecord>> {
        self.0
            .lock()
            .expect("store lock")
            .get_document_at(document_id, sequence)
    }
    fn get_identity_current(
        &self,
        object_id: BlockId,
    ) -> smd_store::StoreResult<Option<smd_store::IdentityRecord>> {
        self.0
            .lock()
            .expect("store lock")
            .get_identity_current(object_id)
    }
    fn list_identities_for_document(
        &self,
        document_id: DocumentId,
        include_tombstones: bool,
    ) -> smd_store::StoreResult<Vec<smd_store::IdentityRecord>> {
        self.0
            .lock()
            .expect("store lock")
            .list_identities_for_document(document_id, include_tombstones)
    }
    fn write_document_checkpoint(
        &mut self,
        payload: &smd_store::DocumentCheckpointPayload,
        workspace_root: ObjectId,
        now_ms: u64,
    ) -> smd_store::StoreResult<smd_store::CheckpointRecord> {
        self.0
            .lock()
            .expect("store lock")
            .write_document_checkpoint(payload, workspace_root, now_ms)
    }
    fn load_latest_checkpoint(
        &self,
        document_id: DocumentId,
        max_sequence: Sequence,
    ) -> smd_store::StoreResult<
        Option<(
            smd_store::CheckpointRecord,
            smd_store::DocumentCheckpointPayload,
        )>,
    > {
        self.0
            .lock()
            .expect("store lock")
            .load_latest_checkpoint(document_id, max_sequence)
    }
    fn replay_document_identities(
        &self,
        document_id: DocumentId,
        target_sequence: Sequence,
        allow_older_fallback: bool,
    ) -> smd_store::StoreResult<smd_store::ReplayedDocumentState> {
        self.0
            .lock()
            .expect("store lock")
            .replay_document_identities(document_id, target_sequence, allow_older_fallback)
    }
    fn upsert_projection_intent(
        &mut self,
        intent: &ProjectionIntentRecord,
    ) -> smd_store::StoreResult<()> {
        self.0
            .lock()
            .expect("store lock")
            .upsert_projection_intent(intent)
    }
    fn get_projection_intent(
        &self,
        document_id: DocumentId,
    ) -> smd_store::StoreResult<Option<ProjectionIntentRecord>> {
        self.0
            .lock()
            .expect("store lock")
            .get_projection_intent(document_id)
    }
    fn put_file_observation(
        &mut self,
        obs: &smd_store::FileObservationRecord,
    ) -> smd_store::StoreResult<()> {
        self.0.lock().expect("store lock").put_file_observation(obs)
    }
    fn add_pin(&mut self, pin: &smd_store::PinRecord) -> smd_store::StoreResult<()> {
        self.0.lock().expect("store lock").add_pin(pin)
    }
    fn remove_pin(&mut self, pin_id: Uuid) -> smd_store::StoreResult<bool> {
        self.0.lock().expect("store lock").remove_pin(pin_id)
    }
    fn put_derived(&mut self, record: &smd_store::DerivedRecord) -> smd_store::StoreResult<()> {
        self.0.lock().expect("store lock").put_derived(record)
    }
    fn upsert_index_state(
        &mut self,
        state: &smd_store::IndexStateRecord,
    ) -> smd_store::StoreResult<()> {
        self.0.lock().expect("store lock").upsert_index_state(state)
    }
    fn set_history_retention_sequence(&mut self, sequence: Sequence) -> smd_store::StoreResult<()> {
        self.0
            .lock()
            .expect("store lock")
            .set_history_retention_sequence(sequence)
    }
    fn wal_checkpoint_passive(&mut self) -> smd_store::StoreResult<smd_store::WalCheckpointReport> {
        self.0.lock().expect("store lock").wal_checkpoint_passive()
    }
    fn backup_to(&self, dest: &Path) -> smd_store::StoreResult<smd_store::BackupReport> {
        self.0.lock().expect("store lock").backup_to(dest)
    }
    fn verify_integrity(&self) -> smd_store::StoreResult<smd_store::IntegrityReport> {
        self.0.lock().expect("store lock").verify_integrity()
    }
    fn collect_garbage(
        &mut self,
        now_ms: u64,
        batch_limit: usize,
    ) -> smd_store::StoreResult<smd_store::GcReport> {
        self.0
            .lock()
            .expect("store lock")
            .collect_garbage(now_ms, batch_limit)
    }
}

/// Production-architecture local SMD authority engine (W05).
pub struct DurableEngine {
    config: EngineConfig,
    clock: Arc<dyn Clock>,
    ids: Mutex<Box<dyn IdSource>>,
    store: Mutex<SqliteStore>,
    /// Single commit coordinator mutex (distinct from read snapshots and preparation).
    writer_lock: Mutex<()>,
    catalog: SnapshotCatalog,
    contexts: ContextManager,
    events: EventLog,
    known_objects: Mutex<BTreeSet<ObjectId>>,
    mutations_since_checkpoint: Mutex<BTreeMap<DocumentId, u64>>,
    admission_halted: AtomicBool,
    faults: EngineFaultInjector,
}

impl DurableEngine {
    pub fn create(
        path: impl AsRef<Path>,
        workspace_id: WorkspaceId,
        config: EngineConfig,
    ) -> Result<Self> {
        Self::create_with_sources(
            path,
            workspace_id,
            config,
            Arc::new(SystemClock),
            Box::new(RandomIds),
        )
    }

    pub fn create_with_sources(
        path: impl AsRef<Path>,
        workspace_id: WorkspaceId,
        config: EngineConfig,
        clock: Arc<dyn Clock>,
        ids: Box<dyn IdSource>,
    ) -> Result<Self> {
        config.limits.validate()?;
        let now_ms = clock.now_millis();
        let store = SqliteStore::create(path, workspace_id, now_ms, config.store_config.clone())
            .map_err(map_store_error)?;
        Self::from_store(store, config, clock, ids)
    }

    pub fn open(path: impl AsRef<Path>, config: EngineConfig) -> Result<Self> {
        Self::open_with_sources(path, config, Arc::new(SystemClock), Box::new(RandomIds))
    }

    pub fn open_with_sources(
        path: impl AsRef<Path>,
        config: EngineConfig,
        clock: Arc<dyn Clock>,
        ids: Box<dyn IdSource>,
    ) -> Result<Self> {
        config.limits.validate()?;
        let store =
            SqliteStore::open(path, config.store_config.clone()).map_err(map_store_error)?;
        Self::from_store(store, config, clock, ids)
    }

    fn from_store(
        store: SqliteStore,
        config: EngineConfig,
        clock: Arc<dyn Clock>,
        ids: Box<dyn IdSource>,
    ) -> Result<Self> {
        let header = store.header().map_err(map_store_error)?;
        let catalog = SnapshotCatalog::bootstrap_from_store(&store)?;
        let contexts = ContextManager::new(config.limits.clone())?;
        let events = EventLog::new(header.epoch, header.head_sequence, config.max_events);
        Ok(Self {
            config,
            clock,
            ids: Mutex::new(ids),
            store: Mutex::new(store),
            writer_lock: Mutex::new(()),
            catalog,
            contexts,
            events,
            known_objects: Mutex::new(BTreeSet::new()),
            mutations_since_checkpoint: Mutex::new(BTreeMap::new()),
            admission_halted: AtomicBool::new(false),
            faults: EngineFaultInjector::new(),
        })
    }

    pub fn faults(&self) -> &EngineFaultInjector {
        &self.faults
    }

    pub fn is_admission_halted(&self) -> bool {
        self.admission_halted.load(Ordering::Acquire)
    }

    fn ensure_healthy(&self) -> Result<()> {
        if self.is_admission_halted() {
            return Err(SmdError::new(
                ErrorKind::RecoveryRequired,
                "durable commit succeeded before memory publication; call recover() before serving latest state",
            ));
        }
        Ok(())
    }

    /// Recover in-memory snapshot publication from the durable SQLite store after a
    /// post-commit publication fault (`AfterPersistBeforePublish`, STORAGE.md §9).
    pub fn recover(&self) -> Result<Snapshot> {
        let _writer = self.writer_lock.lock().expect("writer lock");
        let store = self.store.lock().expect("store lock");
        store.verify_integrity().map_err(map_store_error)?;
        let fresh_catalog = SnapshotCatalog::bootstrap_from_store(&*store)?;
        let head = fresh_catalog.latest();
        self.catalog.publish(Arc::clone(&head));
        self.events.reset(head.epoch, head.sequence);
        self.known_objects
            .lock()
            .expect("known_objects lock")
            .clear();
        self.admission_halted.store(false, Ordering::Release);
        Ok(head.snapshot_id())
    }

    pub fn latest_snapshot(&self) -> Result<Arc<WorkspaceSnapshot>> {
        self.ensure_healthy()?;
        Ok(self.catalog.latest())
    }

    pub fn catalog_stats(&self) -> CatalogStats {
        self.catalog.stats()
    }

    pub fn limits(&self) -> &Limits {
        &self.config.limits
    }

    pub fn db_path(&self) -> std::path::PathBuf {
        self.store.lock().expect("store lock").path().to_path_buf()
    }

    pub fn workspace_header(&self) -> Result<smd_store::WorkspaceHeader> {
        self.store
            .lock()
            .expect("store lock")
            .header()
            .map_err(map_store_error)
    }

    pub fn active_context_count(&self) -> usize {
        self.contexts.active_count()
    }

    pub fn wal_checkpoint_passive(&self) -> Result<smd_store::WalCheckpointReport> {
        let _writer = self.writer_lock.lock().expect("writer lock");
        self.store
            .lock()
            .expect("store lock")
            .wal_checkpoint_passive()
            .map_err(map_store_error)
    }

    /// Estimate resident document payload + metadata bytes in the latest snapshot.
    pub fn estimated_resident_bytes(&self) -> usize {
        let snap = self.catalog.latest();
        snap.documents
            .iter()
            .filter_map(|(_, entry)| entry.loaded_if_resident())
            .fold(0usize, |sum, doc| sum.saturating_add(doc.estimated_bytes))
    }

    /// Evict unpinned resident `LoadedDocument`s from the current snapshot, returning
    /// the evicted `Arc<LoadedDocument>`s so callers can drop them off the critical path
    /// (e.g., via an asynchronous bounded reclaimer).
    pub fn take_evictable_documents(&self, max_evictions: usize) -> Vec<Arc<LoadedDocument>> {
        let snap = self.catalog.latest();
        let mut evicted = Vec::new();
        for (_, entry) in snap.documents.iter() {
            if evicted.len() >= max_evictions {
                break;
            }
            if let Some(doc) = entry.loaded_if_resident() {
                // Only evict when no external request/snapshot holds an extra strong ref
                // besides `entry` and our local `doc` handle (strong_count <= 2).
                if Arc::strong_count(&doc) <= 2 {
                    entry.evict_loaded();
                    evicted.push(doc);
                }
            }
        }
        evicted
    }

    pub fn load_document(
        &self,
        snapshot: &WorkspaceSnapshot,
        document_id: DocumentId,
    ) -> Result<Arc<LoadedDocument>> {
        let view = LockedStoreView(&self.store);
        self.catalog.load_document(&view, snapshot, document_id)
    }

    pub fn open_context(
        &self,
        principal: &str,
        requested_snapshot: Option<Snapshot>,
        lease_ms: Option<u64>,
        issue_proposal_ticket: bool,
    ) -> Result<(ContextLease, Option<String>)> {
        self.ensure_healthy()?;
        let now_ms = self.clock.now_millis();
        let view = LockedStoreView(&self.store);
        let snap = match requested_snapshot {
            Some(s) => self.catalog.snapshot_at(&view, s)?,
            None => self.catalog.latest(),
        };
        let context_id = ContextId::from_uuid(self.ids.lock().expect("ids lock").next_uuid())?;
        let lease = self
            .contexts
            .open_context(context_id, principal, snap, lease_ms, now_ms)?;
        let ticket = if issue_proposal_ticket {
            let (token, _regressed) = self
                .store
                .lock()
                .expect("store lock")
                .issue_proposal_ticket(principal, context_id, now_ms, self.config.proposal_ttl_ms)
                .map_err(map_store_error)?;
            Some(token)
        } else {
            None
        };
        Ok((lease, ticket))
    }

    pub fn renew_context(
        &self,
        context_id: ContextId,
        principal: &str,
        extend_ms: u64,
    ) -> Result<ContextLease> {
        self.contexts
            .renew_context(context_id, principal, extend_ms, self.clock.now_millis())
    }

    pub fn close_context(&self, context_id: ContextId) -> bool {
        self.contexts.close_context(context_id)
    }

    pub fn evict_expired_contexts(&self) -> usize {
        self.contexts.evict_expired(self.clock.now_millis())
    }

    pub fn read_block(
        &self,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        block_id: BlockId,
        raw: bool,
    ) -> Result<BlockReadResult> {
        let view = LockedStoreView(&self.store);
        self.contexts.read_block(
            &self.catalog,
            &view,
            context_id,
            principal,
            document_id,
            block_id,
            raw,
            self.clock.now_millis(),
        )
    }

    pub fn read_section(
        &self,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        section_id: BlockId,
    ) -> Result<SectionReadResult> {
        let view = LockedStoreView(&self.store);
        self.contexts.read_section(
            &self.catalog,
            &view,
            context_id,
            principal,
            document_id,
            section_id,
            self.clock.now_millis(),
        )
    }

    pub fn read_range(
        &self,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        range: Range<usize>,
        raw: bool,
    ) -> Result<RangeReadResult> {
        let view = LockedStoreView(&self.store);
        self.contexts.read_range(
            &self.catalog,
            &view,
            context_id,
            principal,
            document_id,
            range,
            raw,
            self.clock.now_millis(),
        )
    }

    pub fn read_outline(
        &self,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        max_depth: u8,
        limit: usize,
    ) -> Result<OutlineReadResult> {
        let view = LockedStoreView(&self.store);
        self.contexts.read_outline(
            &self.catalog,
            &view,
            context_id,
            principal,
            document_id,
            max_depth,
            limit,
            self.clock.now_millis(),
        )
    }

    pub fn observe_scope(
        &self,
        context_id: ContextId,
        principal: &str,
        selector: ScopeSelector,
    ) -> Result<(ScopeDescriptor, u64)> {
        let view = LockedStoreView(&self.store);
        self.contexts.observe_scope(
            &self.catalog,
            &view,
            context_id,
            principal,
            selector,
            self.clock.now_millis(),
        )
    }

    pub fn observe_catalog(
        &self,
        context_id: ContextId,
        principal: &str,
    ) -> Result<(Revision, u64)> {
        self.contexts
            .observe_catalog(context_id, principal, self.clock.now_millis())
    }

    pub fn changes(&self, cursor: Option<EventCursor>, limit: usize) -> Result<EventPage> {
        self.ensure_healthy()?;
        self.events.read_since(cursor, limit)
    }

    /// Durably retain an immutable proposal, freezing the context's observed read set
    /// and issuing an authenticated HMAC `commit_ticket`.
    pub fn propose(
        &self,
        principal: &str,
        request: ProposalRequest,
    ) -> Result<DurableProposalReceipt> {
        self.ensure_healthy()?;
        let now_ms = self.clock.now_millis();

        // Check structural quotas before retention.
        if request.operations.is_empty()
            || request.operations.len() > self.config.limits.operations_per_transaction
        {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "operation count must be within configured bounds",
            ));
        }
        let changed = request
            .operations
            .iter()
            .try_fold(0usize, |sum, op| sum.checked_add(op.changed_bytes()))
            .ok_or_else(|| {
                SmdError::new(ErrorKind::ResourceExhausted, "changed byte count overflow")
            })?;
        if changed > self.config.limits.proposal_changed_bytes {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "proposal changed-byte limit exceeded",
            ));
        }
        let touched_docs = request
            .operations
            .iter()
            .filter_map(Operation::document_id)
            .collect::<BTreeSet<_>>()
            .len()
            + request
                .operations
                .iter()
                .filter(|op| matches!(op, Operation::CreateDocument { .. }))
                .count();
        if touched_docs > self.config.limits.documents_per_transaction {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "transaction document limit exceeded",
            ));
        }

        // Compute semantic request digest excluding transport/ticket fields (PROTOCOL.md §1).
        let semantic_value = serde_json::json!({
            "context_id": request.context_id,
            "operations": &request.operations,
            "additional_preconditions": &request.additional_preconditions,
            "parent_proposal_id": request.parent_proposal_id,
        });
        let request_digest = bounded_canonical_digest(
            DOMAIN_REQUEST_DIGEST,
            &semantic_value,
            self.config.limits.request_bytes,
        )
        .map_err(map_store_error)?;

        // Check if an optional proposal_ticket already has a retained outcome BEFORE requiring
        // the context to remain live (PROTOCOL.md §4)!
        if let Some(ref ticket_token) = request.proposal_ticket {
            let store = self.store.lock().expect("store lock");
            if let Ok(header) = store.header() {
                // Attempt replay via retain_proposal only if context is expired — or handle via
                // freeze fallback: try freeze first; if ContextExpired AND proposal_ticket present,
                // delegate to store.retain_proposal which checks prior outcome first!
                drop(store);
                if let Err(err) =
                    self.contexts
                        .freeze_read_set(request.context_id, principal, now_ms)
                {
                    if err.kind == ErrorKind::ContextExpired {
                        let dummy_id =
                            ProposalId::from_uuid(self.ids.lock().expect("ids lock").next_uuid())?;
                        let retained = self
                            .store
                            .lock()
                            .expect("store lock")
                            .retain_proposal(RetainProposalRequest {
                                proposal_id: dummy_id,
                                principal: principal.to_string(),
                                operations_json: b"{}".to_vec(),
                                frozen_reads_json: b"{}".to_vec(),
                                base_epoch: header.epoch,
                                base_sequence: Sequence::ZERO,
                                digest: request_digest,
                                status: ProposalStatus::Retained,
                                now_ms,
                                proposal_ttl_ms: self.config.proposal_ttl_ms,
                                commit_ticket_ttl_ms: self.config.commit_ticket_ttl_ms,
                                parent_proposal_id: request.parent_proposal_id,
                                proposal_ticket: Some(ProposalTicketInput {
                                    token: ticket_token.clone(),
                                    context_id: request.context_id,
                                    request_digest,
                                }),
                            })
                            .map_err(map_store_error)?;
                        if retained.replayed {
                            let stored_ops: StoredProposalOperations =
                                serde_json::from_slice(&retained.proposal.operations_json)
                                    .unwrap_or(StoredProposalOperations {
                                        operations: vec![],
                                        read_set_generation: 0,
                                    });
                            return Ok(DurableProposalReceipt {
                                proposal_id: retained.proposal.proposal_id,
                                commit_ticket: retained.commit_ticket,
                                base_snapshot: Snapshot {
                                    epoch: retained.proposal.base_epoch,
                                    sequence: retained.proposal.base_sequence,
                                },
                                read_set_generation: stored_ops.read_set_generation,
                                replayed: true,
                                durable: true,
                            });
                        }
                    }
                    return Err(err);
                }
            }
        }

        let frozen = self
            .contexts
            .freeze_read_set(request.context_id, principal, now_ms)?;
        let mut merged_reads: BTreeMap<DependencyKey, Revision> =
            frozen.dependencies.into_iter().collect();
        for cond in &request.additional_preconditions {
            let key = DependencyKey::new(cond.kind, cond.target_id.clone());
            if let Some(prev) = merged_reads.insert(key, cond.revision)
                && prev != cond.revision
            {
                return Err(SmdError::new(
                    ErrorKind::StaleRead,
                    "additional precondition cannot override observed revision",
                ));
            }
        }
        if merged_reads.len() > self.config.limits.dependencies_per_context {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "dependency limit exceeded",
            ));
        }
        if let Some(parent_id) = request.parent_proposal_id {
            let exists = self
                .store
                .lock()
                .expect("store lock")
                .get_proposal(parent_id)
                .map_err(map_store_error)?
                .is_some();
            if !exists {
                return Err(SmdError::new(
                    ErrorKind::InvalidRequest,
                    "parent proposal does not exist",
                ));
            }
        }

        let ops_payload = StoredProposalOperations {
            operations: request.operations,
            read_set_generation: frozen.generation,
        };
        let reads_payload = StoredFrozenReads {
            dependencies: merged_reads.into_iter().collect(),
        };
        let operations_json = serde_json::to_vec(&ops_payload)
            .map_err(|e| SmdError::new(ErrorKind::InvalidRequest, e.to_string()))?;
        let frozen_reads_json = serde_json::to_vec(&reads_payload)
            .map_err(|e| SmdError::new(ErrorKind::InvalidRequest, e.to_string()))?;
        let proposal_digest = smd_store::crypto::sha256_domain(
            DOMAIN_PROPOSAL_DIGEST,
            &[operations_json.as_slice(), frozen_reads_json.as_slice()].concat(),
        );
        let proposal_id = ProposalId::from_uuid(self.ids.lock().expect("ids lock").next_uuid())?;

        let retained = self
            .store
            .lock()
            .expect("store lock")
            .retain_proposal(RetainProposalRequest {
                proposal_id,
                principal: principal.to_string(),
                operations_json,
                frozen_reads_json,
                base_epoch: frozen.snapshot.epoch,
                base_sequence: frozen.snapshot.sequence,
                digest: proposal_digest,
                status: ProposalStatus::Retained,
                now_ms,
                proposal_ttl_ms: self.config.proposal_ttl_ms,
                commit_ticket_ttl_ms: self.config.commit_ticket_ttl_ms,
                parent_proposal_id: request.parent_proposal_id,
                proposal_ticket: request.proposal_ticket.map(|token| ProposalTicketInput {
                    token,
                    context_id: request.context_id,
                    request_digest,
                }),
            })
            .map_err(map_store_error)?;

        let stored_ops: StoredProposalOperations = serde_json::from_slice(
            &retained.proposal.operations_json,
        )
        .unwrap_or(StoredProposalOperations {
            operations: vec![],
            read_set_generation: frozen.generation,
        });

        Ok(DurableProposalReceipt {
            proposal_id: retained.proposal.proposal_id,
            commit_ticket: retained.commit_ticket,
            base_snapshot: Snapshot {
                epoch: retained.proposal.base_epoch,
                sequence: retained.proposal.base_sequence,
            },
            read_set_generation: stored_ops.read_set_generation,
            replayed: retained.replayed,
            durable: true,
        })
    }

    /// Execute the full W05 prepare -> revalidate -> bounded re-prepare -> persist -> publish
    /// commit pipeline for a retained proposal.
    pub fn commit(
        &self,
        principal: &str,
        proposal_id: ProposalId,
        commit_ticket: &str,
    ) -> Result<DurableCommitOutcome> {
        self.commit_with_interleave(principal, proposal_id, commit_ticket, |_| {})
    }

    /// Same as `commit`, invoking `before_writer_lock(attempt_index)` after lock-free
    /// preparation and before acquiring the single commit writer lock (for deterministic
    /// concurrent interleaving and bounded re-preparation tests).
    pub fn commit_with_interleave<F>(
        &self,
        principal: &str,
        proposal_id: ProposalId,
        commit_ticket: &str,
        mut before_writer_lock: F,
    ) -> Result<DurableCommitOutcome>
    where
        F: FnMut(usize),
    {
        self.ensure_healthy()?;
        let now_ms = self.clock.now_millis();

        // 1. Load retained proposal & compute canonical commit request digest.
        let proposal = self
            .store
            .lock()
            .expect("store lock")
            .get_proposal(proposal_id)
            .map_err(map_store_error)?
            .ok_or_else(|| SmdError::new(ErrorKind::InvalidRequest, "proposal does not exist"))?;
        if proposal.principal != principal {
            return Err(SmdError::new(
                ErrorKind::Unauthorized,
                "proposal belongs to another principal",
            ));
        }

        let commit_req_digest = bounded_canonical_digest(
            DOMAIN_REQUEST_DIGEST,
            &serde_json::json!({ "proposal_id": proposal_id }),
            self.config.limits.request_bytes,
        )
        .map_err(map_store_error)?;

        // Check for a retained prior attempt FIRST (replaying original outcome even if
        // proposal or ticket later expired, PROTOCOL.md §5).
        if let Some(replayed) = self.try_replay_commit(
            principal,
            proposal_id,
            commit_ticket,
            commit_req_digest,
            now_ms,
        )? {
            return replayed;
        }

        if now_ms > proposal.expires_at_ms {
            return Err(SmdError::new(
                ErrorKind::ProposalExpired,
                "proposal retention deadline has passed",
            ));
        }

        let stored_ops: StoredProposalOperations =
            serde_json::from_slice(&proposal.operations_json)
                .map_err(|e| SmdError::new(ErrorKind::RecoveryRequired, e.to_string()))?;
        let stored_reads: StoredFrozenReads =
            serde_json::from_slice(&proposal.frozen_reads_json)
                .map_err(|e| SmdError::new(ErrorKind::RecoveryRequired, e.to_string()))?;

        let view = LockedStoreView(&self.store);
        let base_snapshot = self.catalog.snapshot_at(
            &view,
            Snapshot {
                epoch: proposal.base_epoch,
                sequence: proposal.base_sequence,
            },
        )?;

        let max_attempts = self.config.max_reprepares.saturating_add(1);
        for attempt in 0..max_attempts {
            // 2. PREPARE OUTSIDE WRITER LOCK against immutable snapshot!
            let prep_snapshot = self.catalog.latest();
            let prepared = {
                let mut ids_guard = self.ids.lock().expect("ids lock");
                prepare_mutation(
                    &self.catalog,
                    &view,
                    &self.config.limits,
                    &base_snapshot,
                    &prep_snapshot,
                    &stored_ops.operations,
                    &stored_reads.dependencies,
                    &mut **ids_guard,
                )
            };

            let prepared = match prepared {
                Ok(p) => p,
                Err(err) => {
                    // Record terminal semantic conflict/validation error durably for this ticket.
                    return self.record_and_return_conflict(
                        principal,
                        proposal_id,
                        commit_ticket,
                        commit_req_digest,
                        err,
                        now_ms,
                    );
                }
            };

            // Deterministic test hook: allows injecting concurrent commits right between
            // lock-free preparation and single-writer revalidation!
            before_writer_lock(attempt);

            // 3. ACQUIRE SINGLE COMMIT COORDINATOR LOCK & REVALIDATE.
            let _writer = self.writer_lock.lock().expect("writer lock");
            self.ensure_healthy()?;

            // Re-check durable replay inside writer lock in case a concurrent duplicate arrived.
            if let Some(replayed) = self.try_replay_commit(
                principal,
                proposal_id,
                commit_ticket,
                commit_req_digest,
                now_ms,
            )? {
                return replayed;
            }

            let current_head = self.catalog.latest();
            if let Err(conflict) = revalidate_predicates(
                &self.catalog,
                &view,
                &current_head,
                &prepared.write_preconditions,
                &stored_reads.dependencies,
                &prepared.claimed_path_keys,
            ) {
                return self.record_and_return_conflict(
                    principal,
                    proposal_id,
                    commit_ticket,
                    commit_req_digest,
                    conflict,
                    now_ms,
                );
            }

            // Check if any touched document changed independently since preparation
            // (requiring bounded re-preparation outside the writer lock!).
            // Unrelated cross-document commits do NOT trigger re-preparation!
            if needs_reprepare(&prepared, &current_head) {
                drop(_writer);
                if attempt + 1 < max_attempts {
                    continue;
                }
                // Exhausted bounded re-preparations: return transient PREPARATION_RETRY
                // WITHOUT consuming the ticket or recording a terminal conflict!
                return Err(SmdError::new(
                    ErrorKind::PreparationRetry,
                    "concurrent independent edits to a prepared document exceeded bounded re-preparation attempts; retry with the same ticket",
                ));
            }

            // 4. NO-OP: persist terminal outcome without consuming a content sequence!
            if prepared.is_no_op {
                let outcome = DurableCommitOutcome {
                    status: CommitStatus::NoChange,
                    transaction_id: None,
                    snapshot: current_head.snapshot_id(),
                    changed_documents: vec![],
                    created_documents: vec![],
                    deleted_documents: vec![],
                    replayed: false,
                    durable: true,
                    reprepares: attempt,
                };
                let encoded = serde_json::to_vec(&StoredCommitResult::Ok(outcome.clone()))
                    .map_err(|e| SmdError::new(ErrorKind::InvalidRequest, e.to_string()))?;
                let (stored_bytes, was_replayed) = self
                    .store
                    .lock()
                    .expect("store lock")
                    .record_terminal_attempt(
                        principal,
                        proposal_id,
                        commit_ticket,
                        commit_req_digest,
                        ProposalStatus::Retained,
                        encoded,
                        now_ms,
                        self.config.attempt_ttl_ms,
                    )
                    .map_err(map_store_error)?;
                if was_replayed {
                    return decode_stored_result(&stored_bytes, true);
                }
                return Ok(outcome);
            }

            // 5. CONSTRUCT FINAL IMMUTABLE CANDIDATE & PERSIST BEFORE PUBLISH.
            let next_seq = current_head.sequence.next()?;
            let next_rev = Revision::new(current_head.epoch.as_uuid(), next_seq.get())?;
            let tx_id = TransactionId::from_uuid(self.ids.lock().expect("ids lock").next_uuid())?;

            let mut new_documents = current_head.documents.clone();
            let mut new_paths = current_head.paths.clone();
            let mut new_tombstones = current_head.tombstones.clone();
            let mut new_objects = BTreeMap::new();
            let mut doc_versions = Vec::new();
            let mut identity_updates = Vec::new();
            let mut identity_deltas = Vec::new();
            let mut projection_intents = Vec::new();
            let mut touched_summaries = Vec::new();
            let mut generated_ids = Vec::new();
            let mut checkpoints_to_write = Vec::new();
            let mut changed_docs = Vec::new();
            let mut created_docs = Vec::new();
            let mut deleted_docs = Vec::new();
            let mut touched_blocks = Vec::new();
            let mut any_content_changed = false;
            let mut any_catalog_changed = false;

            let known = self
                .known_objects
                .lock()
                .expect("known_objects lock")
                .clone();
            let mut mut_counts = self
                .mutations_since_checkpoint
                .lock()
                .expect("checkpoint counter lock");

            for change in prepared.document_changes {
                let doc_id = change.document_id;
                let is_create = change.is_create;
                let is_delete = change.is_delete;
                if change.source_changed || is_create || is_delete {
                    any_content_changed = true;
                }
                if is_create || is_delete || change.path_changed {
                    any_catalog_changed = true;
                }

                let count = mut_counts.entry(doc_id).or_insert(0);
                *count = count.saturating_add(1);
                let should_checkpoint =
                    !is_delete && (is_create || *count >= self.config.checkpoint_every.max(1));

                let export = change
                    .new_source
                    .export_objects(&known)
                    .map_err(|e| SmdError::new(ErrorKind::RecoveryRequired, e.to_string()))?;
                for (id, obj) in export.objects {
                    new_objects.insert(id, obj);
                }

                // Remove old path_key if renamed or deleted.
                if let Some(old_entry) = current_head.document_entry(doc_id)
                    && (is_delete || old_entry.path_key != change.path_key)
                {
                    new_paths = new_paths.remove(&old_entry.path_key);
                }

                let finalized =
                    finalize_document_change(change, next_seq, next_rev, should_checkpoint)?;
                if should_checkpoint {
                    *count = 0;
                }

                for tomb in &finalized.tombstones {
                    new_tombstones = new_tombstones.insert(tomb.object_id, tomb.clone());
                }
                for delta in &finalized.identity_deltas {
                    touched_blocks.push(delta.object_id);
                }
                generated_ids.extend(finalized.generated_ids.iter().copied());
                identity_updates.extend(finalized.identity_records);
                identity_deltas.extend(finalized.identity_deltas);

                projection_intents.push(ProjectionIntentRecord {
                    document_id: doc_id,
                    desired_sequence: next_seq,
                    desired_path: finalized.version_record.path.clone(),
                    desired_deleted: is_delete,
                    prior_sequence: None,
                    prior_path: None,
                    prior_digest: None,
                    status: ProjectionStatus::Pending,
                    observed_conflict_id: None,
                    error_detail: None,
                });

                touched_summaries.push(DocumentCommitSummary {
                    document_id: doc_id,
                    path: finalized.version_record.path.clone(),
                    deleted: is_delete,
                    source_root: finalized.version_record.source_root,
                    splices: finalized.splices,
                });

                if let Some(chk) = finalized.checkpoint_payload {
                    checkpoints_to_write.push(chk);
                }

                if is_delete {
                    new_documents = new_documents.remove(&doc_id);
                    deleted_docs.push(doc_id);
                } else {
                    new_paths = new_paths.insert(finalized.entry.path_key.clone(), doc_id);
                    new_documents = new_documents.insert(doc_id, finalized.entry);
                    if is_create {
                        created_docs.push(doc_id);
                    }
                }
                changed_docs.push(doc_id);
                doc_versions.push(finalized.version_record);
            }
            drop(mut_counts);

            let new_workspace_root =
                compute_workspace_root(current_head.head_root, next_seq, &doc_versions);
            let new_snapshot_id = Snapshot {
                epoch: current_head.epoch,
                sequence: next_seq,
            };
            let outcome = DurableCommitOutcome {
                status: CommitStatus::Accepted,
                transaction_id: Some(tx_id),
                snapshot: new_snapshot_id,
                changed_documents: changed_docs.clone(),
                created_documents: created_docs.clone(),
                deleted_documents: deleted_docs.clone(),
                replayed: false,
                durable: true,
                reprepares: attempt,
            };
            let terminal_result = serde_json::to_vec(&StoredCommitResult::Ok(outcome.clone()))
                .map_err(|e| SmdError::new(ErrorKind::InvalidRequest, e.to_string()))?;

            let exported_keys: Vec<ObjectId> = new_objects.keys().copied().collect();
            let commit_entry = CommitEntry {
                transaction_id: tx_id,
                expected_head_sequence: current_head.sequence,
                expected_head_root: current_head.head_root,
                new_workspace_root,
                principal: principal.to_string(),
                proposal_id: Some(proposal_id),
                commit_ticket: Some(CommitTicketInput {
                    token: commit_ticket.to_string(),
                    request_digest: commit_req_digest,
                    terminal_result,
                    now_ms,
                    attempt_ttl_ms: self.config.attempt_ttl_ms,
                }),
                new_objects,
                document_versions: doc_versions,
                identity_updates,
                identity_deltas,
                projection_intents,
                commit_envelope: CommitEnvelope {
                    format_version: COMMIT_ENVELOPE_VERSION,
                    transaction_id: tx_id,
                    sequence: next_seq,
                    principal: principal.to_string(),
                    proposal_id: Some(proposal_id),
                    prev_workspace_root: current_head.head_root,
                    new_workspace_root,
                    touched_documents: touched_summaries,
                    generated_ids,
                },
                timestamp_ms: now_ms,
            };

            // Failpoint 1: Before durable SQLite commit (nothing persisted, nothing published).
            if self.faults.take(EngineFailpoint::BeforePersist) {
                return Err(SmdError::new(
                    ErrorKind::StoreUnavailable,
                    "injected failure before durable persistence",
                ));
            }

            // Persist durably in SQLite FIRST.
            let batch_outcomes = {
                let mut store = self.store.lock().expect("store lock");
                let res = store
                    .commit_batch(vec![commit_entry])
                    .map_err(map_store_error)?;
                // Persist document checkpoints if scheduled.
                if matches!(res.first(), Some(CommitEntryOutcome::Committed { .. })) {
                    for chk in &checkpoints_to_write {
                        store
                            .write_document_checkpoint(chk, new_workspace_root, now_ms)
                            .map_err(map_store_error)?;
                    }
                }
                res
            };

            if let Some(CommitEntryOutcome::Replayed { terminal_result }) = batch_outcomes.first() {
                return decode_stored_result(terminal_result, true);
            }

            self.known_objects
                .lock()
                .expect("known_objects lock")
                .extend(exported_keys);

            // Failpoint 2: Durable SQLite commit SUCCEEDED, but memory root publication fails!
            // Per SMD-0.1 §7 & STORAGE.md §9: stop serving latest state until recover().
            if self.faults.take(EngineFailpoint::AfterPersistBeforePublish) {
                self.admission_halted.store(true, Ordering::Release);
                return Err(SmdError::new(
                    ErrorKind::RecoveryRequired,
                    "injected failure after durable commit before atomic root publication; recovery required",
                ));
            }

            // 6. ATOMIC PUBLICATION OF IMMUTABLE WORKSPACE ROOT.
            let new_catalog_rev = if any_catalog_changed {
                next_rev
            } else {
                current_head.catalog_revision
            };
            let new_content_rev = if any_content_changed {
                next_rev
            } else {
                current_head.workspace_content_revision
            };
            let new_snapshot = Arc::new(WorkspaceSnapshot {
                workspace_id: current_head.workspace_id,
                epoch: current_head.epoch,
                sequence: next_seq,
                head_root: new_workspace_root,
                catalog_revision: new_catalog_rev,
                workspace_content_revision: new_content_rev,
                documents: new_documents,
                paths: new_paths,
                tombstones: new_tombstones,
            });
            self.catalog.publish(new_snapshot);

            // 7. PUBLISH POST-ACCEPTANCE INVALIDATION EVENT (ONLY AFTER DURABLE ACCEPTANCE).
            let mut invalidated_scopes = vec![ScopeHandle::derive(
                current_head.workspace_id,
                &ScopeSelector::Workspace,
            )];
            for &doc_id in &changed_docs {
                invalidated_scopes.push(ScopeHandle::derive(
                    current_head.workspace_id,
                    &ScopeSelector::Document {
                        document_id: doc_id,
                    },
                ));
            }
            self.events.publish(InvalidationEvent {
                epoch: current_head.epoch,
                sequence: next_seq,
                transaction_id: tx_id,
                touched_documents: changed_docs,
                created_documents: created_docs,
                deleted_documents: deleted_docs,
                touched_blocks,
                invalidated_scopes,
            });

            // Failpoint 3: Persisted AND published, response lost before reaching caller.
            if self
                .faults
                .take(EngineFailpoint::AfterPublishBeforeResponse)
            {
                return Err(SmdError::new(
                    ErrorKind::StoreUnavailable,
                    "injected disconnect after publication before response; retry with same ticket",
                ));
            }

            return Ok(outcome);
        }

        Err(SmdError::new(
            ErrorKind::PreparationRetry,
            "bounded re-preparation exhausted",
        ))
    }

    fn try_replay_commit(
        &self,
        principal: &str,
        proposal_id: ProposalId,
        commit_ticket: &str,
        request_digest: [u8; 32],
        now_ms: u64,
    ) -> Result<Option<Result<DurableCommitOutcome>>> {
        let store = self.store.lock().expect("store lock");
        let header = store.header().map_err(map_store_error)?;
        // Decode ticket nonce without mutating store; let store authenticate via record/commit
        // or inspect prior attempt directly when token matches.
        let nonce = match extract_unverified_nonce(commit_ticket) {
            Some(n) => n,
            None => return Ok(None),
        };
        let Some(existing) = store
            .lookup_attempt(smd_store::TicketKind::Commit, nonce)
            .map_err(map_store_error)?
        else {
            return Ok(None);
        };
        // Delegate full HMAC/principal/subject/digest authentication to `record_terminal_attempt`
        // (which checks HMAC + prior outcome first without mutating!).
        drop(store);
        let _ = (header, now_ms);
        if existing.proposal_id != Some(proposal_id) {
            return Err(SmdError::new(
                ErrorKind::Unauthorized,
                "commit ticket belongs to another proposal",
            ));
        }
        let mut store = self.store.lock().expect("store lock");
        match store.record_terminal_attempt(
            principal,
            proposal_id,
            commit_ticket,
            request_digest,
            ProposalStatus::Retained,
            Vec::new(),
            now_ms,
            self.config.attempt_ttl_ms,
        ) {
            Ok((bytes, true)) => Ok(Some(decode_stored_result(&bytes, true))),
            Ok((_, false)) => Err(SmdError::new(
                ErrorKind::RecoveryRequired,
                "expected retained commit replay",
            )),
            Err(err) => Err(map_store_error(err)),
        }
    }

    fn record_and_return_conflict(
        &self,
        principal: &str,
        proposal_id: ProposalId,
        commit_ticket: &str,
        request_digest: [u8; 32],
        err: SmdError,
        now_ms: u64,
    ) -> Result<DurableCommitOutcome> {
        let encoded = serde_json::to_vec(&StoredCommitResult::Err(err.clone()))
            .map_err(|e| SmdError::new(ErrorKind::InvalidRequest, e.to_string()))?;
        let (stored_bytes, was_replayed) = self
            .store
            .lock()
            .expect("store lock")
            .record_terminal_attempt(
                principal,
                proposal_id,
                commit_ticket,
                request_digest,
                ProposalStatus::Conflicted,
                encoded,
                now_ms,
                self.config.attempt_ttl_ms,
            )
            .map_err(map_store_error)?;
        if was_replayed {
            return decode_stored_result(&stored_bytes, true);
        }
        Err(err)
    }
}

fn needs_reprepare(prepared: &PreparedMutation, current_head: &WorkspaceSnapshot) -> bool {
    if prepared.prepared_at_sequence == current_head.sequence {
        return false;
    }
    // Check if any existing touched document had an independent edit since preparation.
    for (&doc_id, &(prep_src_rev, prep_path_rev)) in &prepared.touched_doc_versions {
        let Some(entry) = current_head.document_entry(doc_id) else {
            return true;
        };
        if entry.source_revision != prep_src_rev || entry.path_revision != prep_path_rev {
            return true;
        }
    }
    if prepared.catalog_mutating
        && current_head.catalog_revision != prepared.prepared_catalog_revision
    {
        return true;
    }
    false
}

fn decode_stored_result(bytes: &[u8], mark_replayed: bool) -> Result<DurableCommitOutcome> {
    let parsed: StoredCommitResult = serde_json::from_slice(bytes)
        .map_err(|e| SmdError::new(ErrorKind::RecoveryRequired, e.to_string()))?;
    match parsed {
        StoredCommitResult::Ok(mut outcome) => {
            if mark_replayed {
                outcome.replayed = true;
            }
            Ok(outcome)
        }
        StoredCommitResult::Err(err) => Err(err),
    }
}

/// Extract the 16-byte nonce from a `smdt1.<b64payload>.<b64tag>` token for read-only
/// prior-attempt lookup; full HMAC verification always runs before trusting any result.
fn extract_unverified_nonce(token: &str) -> Option<[u8; 16]> {
    let rest = token.strip_prefix("smdt1.")?;
    let (payload_b64, _tag) = rest.split_once('.')?;
    let payload = smd_store::crypto::base64url_decode(payload_b64).ok()?;
    if payload.len() < 67 {
        return None;
    }
    payload[51..67].try_into().ok()
}
