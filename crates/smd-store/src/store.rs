//! Durable SQLite storage backend for SMD (`smd-local/0.1`).
//!
//! Enforces SQLite WAL + FULL durability pragmas, content-addressed source
//! objects persisted before referring roots, HMAC-authenticated proposal/commit
//! tickets with clock-regression clamping, atomic commit batches, checkpoint
//! replay, online backups, integrity checks, and mark/sweep garbage collection.

use crate::crypto::{DOMAIN_WORKSPACE_ROOT, TicketSecret, random_nonce_16, sha256_domain};
use crate::error::{StoreError, StoreResult};
use crate::fault::{Failpoint, FaultInjector};
use crate::probe::{
    SqliteSettings, configure_and_verify_connection, create_exclusive_db_file,
    open_existing_connection,
};
use crate::replay::replay_from_checkpoint;
use crate::schema::{CURRENT_SCHEMA_VERSION, apply_migrations_up_to, verify_existing_migrations};
use crate::tickets::{
    TICKET_VERSION, TicketClaims, TicketKind, authenticate_ticket, issue_ticket, validate_principal,
};
use crate::types::{
    AttemptRecord, BackupReport, CHECKPOINT_FORMAT_VERSION, CheckpointRecord, CommitEntry,
    CommitEntryOutcome, CommitEnvelope, CommitRecord, DerivedRecord, DocumentCheckpointPayload,
    DocumentVersionRecord, FileObservationRecord, GcReport, IdentityDelta, IdentityRecord,
    IndexStateRecord, IntegrityReport, PROPOSAL_FORMAT_VERSION, PinRecord, ProjectionIntentRecord,
    ProjectionStatus, ProposalRecord, ProposalStatus, ReplayedDocumentState, RestoreOptions,
    RetainProposalOutcome, RetainProposalRequest, WalCheckpointReport, WorkspaceHeader,
};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};
use smd_text::SourceBuffer;
use smd_text::objects::{DecodeLimits, Object, ObjectError, ObjectId, insert_verified, load};
use smd_types::{
    BlockId, ContextId, Dialect, DocumentId, Epoch, ProposalId, RelativePath, Sequence,
    TransactionId, WorkspaceId,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

pub const DEFAULT_ATTEMPT_RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1000;
pub const DEFAULT_PROPOSAL_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub max_request_bytes: usize,
    pub max_envelope_bytes: usize,
    pub max_checkpoint_bytes: usize,
    pub decode_limits: DecodeLimits,
    pub default_attempt_retention_ms: u64,
    pub default_proposal_retention_ms: u64,
    pub auto_backup_before_migration: bool,
}

impl Default for StoreConfig {
    fn default() -> Self {
        Self {
            max_request_bytes: 8 * 1024 * 1024,
            max_envelope_bytes: 8 * 1024 * 1024,
            max_checkpoint_bytes: 16 * 1024 * 1024,
            decode_limits: DecodeLimits::default(),
            default_attempt_retention_ms: DEFAULT_ATTEMPT_RETENTION_MS,
            default_proposal_retention_ms: DEFAULT_PROPOSAL_RETENTION_MS,
            auto_backup_before_migration: true,
        }
    }
}

/// Abstract durable store contract (IMPLEMENTATION.md §3, STORAGE.md §11).
pub trait DurableStore {
    fn header(&self) -> StoreResult<WorkspaceHeader>;
    fn issue_proposal_ticket(
        &mut self,
        principal: &str,
        context_id: ContextId,
        now_ms: u64,
        ttl_ms: u64,
    ) -> StoreResult<(String, bool)>;
    fn issue_commit_ticket(
        &mut self,
        principal: &str,
        proposal_id: ProposalId,
        now_ms: u64,
        ttl_ms: u64,
    ) -> StoreResult<(String, bool)>;
    fn put_objects(&mut self, objects: &BTreeMap<ObjectId, Object>) -> StoreResult<()>;
    fn get_object(&self, id: ObjectId) -> StoreResult<Option<Object>>;
    fn load_source_buffer(&self, root: ObjectId) -> StoreResult<SourceBuffer>;
    fn retain_proposal(
        &mut self,
        request: RetainProposalRequest,
    ) -> StoreResult<RetainProposalOutcome>;
    fn get_proposal(&self, proposal_id: ProposalId) -> StoreResult<Option<ProposalRecord>>;
    fn update_proposal_status(
        &mut self,
        proposal_id: ProposalId,
        expected_metadata_revision: u64,
        new_status: ProposalStatus,
    ) -> StoreResult<ProposalRecord>;
    #[allow(clippy::too_many_arguments)]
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
    ) -> StoreResult<(Vec<u8>, bool)>;
    fn lookup_attempt(
        &self,
        kind: TicketKind,
        nonce: [u8; 16],
    ) -> StoreResult<Option<AttemptRecord>>;
    fn commit_batch(&mut self, entries: Vec<CommitEntry>) -> StoreResult<Vec<CommitEntryOutcome>>;
    fn get_commit(&self, sequence: Sequence) -> StoreResult<Option<CommitRecord>>;
    fn get_document_current(
        &self,
        document_id: DocumentId,
    ) -> StoreResult<Option<DocumentVersionRecord>>;
    fn list_documents_current(
        &self,
        include_deleted: bool,
    ) -> StoreResult<Vec<DocumentVersionRecord>>;
    fn get_document_at(
        &self,
        document_id: DocumentId,
        sequence: Sequence,
    ) -> StoreResult<Option<DocumentVersionRecord>>;
    fn get_identity_current(&self, object_id: BlockId) -> StoreResult<Option<IdentityRecord>>;
    fn list_identities_for_document(
        &self,
        document_id: DocumentId,
        include_tombstones: bool,
    ) -> StoreResult<Vec<IdentityRecord>>;
    fn write_document_checkpoint(
        &mut self,
        payload: &DocumentCheckpointPayload,
        workspace_root: ObjectId,
        now_ms: u64,
    ) -> StoreResult<CheckpointRecord>;
    fn load_latest_checkpoint(
        &self,
        document_id: DocumentId,
        max_sequence: Sequence,
    ) -> StoreResult<Option<(CheckpointRecord, DocumentCheckpointPayload)>>;
    fn replay_document_identities(
        &self,
        document_id: DocumentId,
        target_sequence: Sequence,
        allow_older_fallback: bool,
    ) -> StoreResult<ReplayedDocumentState>;
    fn upsert_projection_intent(&mut self, intent: &ProjectionIntentRecord) -> StoreResult<()>;
    fn get_projection_intent(
        &self,
        document_id: DocumentId,
    ) -> StoreResult<Option<ProjectionIntentRecord>>;
    fn put_file_observation(&mut self, obs: &FileObservationRecord) -> StoreResult<()>;
    fn add_pin(&mut self, pin: &PinRecord) -> StoreResult<()>;
    fn remove_pin(&mut self, pin_id: Uuid) -> StoreResult<bool>;
    fn put_derived(&mut self, record: &DerivedRecord) -> StoreResult<()>;
    fn upsert_index_state(&mut self, state: &IndexStateRecord) -> StoreResult<()>;
    fn set_history_retention_sequence(&mut self, sequence: Sequence) -> StoreResult<()>;
    fn wal_checkpoint_passive(&mut self) -> StoreResult<WalCheckpointReport>;
    fn backup_to(&self, dest: &Path) -> StoreResult<BackupReport>;
    fn verify_integrity(&self) -> StoreResult<IntegrityReport>;
    fn collect_garbage(&mut self, now_ms: u64, batch_limit: usize) -> StoreResult<GcReport>;
}

/// Deterministic bootstrap workspace root digest for sequence 0.
pub fn empty_workspace_root() -> ObjectId {
    sha256_domain(DOMAIN_WORKSPACE_ROOT, &[])
}

/// Deterministic workspace root digest combining previous root, sequence, and
/// sorted touched document versions.
pub fn compute_workspace_root(
    prev_root: ObjectId,
    sequence: Sequence,
    touched: &[DocumentVersionRecord],
) -> ObjectId {
    let mut sorted: Vec<&DocumentVersionRecord> = touched.iter().collect();
    sorted.sort_by_key(|d| d.document_id);
    let mut buf = Vec::with_capacity(32 + 8 + sorted.len() * 64);
    buf.extend_from_slice(&prev_root);
    buf.extend_from_slice(&sequence.get().to_le_bytes());
    for doc in sorted {
        buf.extend_from_slice(doc.document_id.as_uuid().as_bytes());
        buf.push(u8::from(doc.deleted));
        buf.extend_from_slice(&doc.source_root);
        let path_bytes = doc.path.as_str().as_bytes();
        buf.extend_from_slice(&(path_bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(path_bytes);
    }
    sha256_domain(DOMAIN_WORKSPACE_ROOT, &buf)
}

pub struct SqliteStore {
    path: PathBuf,
    conn: Connection,
    settings: SqliteSettings,
    config: StoreConfig,
    faults: FaultInjector,
}

impl SqliteStore {
    /// Create a brand-new durable SQLite store at `path` (must not exist).
    pub fn create(
        path: impl AsRef<Path>,
        workspace_id: WorkspaceId,
        now_ms: u64,
        config: StoreConfig,
    ) -> StoreResult<Self> {
        Self::create_with_faults(path, workspace_id, now_ms, config, FaultInjector::new())
    }

    pub fn create_with_faults(
        path: impl AsRef<Path>,
        workspace_id: WorkspaceId,
        now_ms: u64,
        config: StoreConfig,
        faults: FaultInjector,
    ) -> StoreResult<Self> {
        let path = path.as_ref().to_path_buf();
        create_exclusive_db_file(&path)?;
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let settings = configure_and_verify_connection(&conn)?;
        apply_migrations_up_to(&mut conn, CURRENT_SCHEMA_VERSION, now_ms, &faults)?;

        let epoch = Epoch::new();
        let secret = TicketSecret::generate();
        let head_root = empty_workspace_root();
        conn.execute(
            r#"INSERT INTO workspace (
                id, singleton, epoch, schema_version, head_sequence, head_root,
                ticket_signing_secret, last_issuance_ms, history_retention_sequence,
                attempt_retention_ms, proposal_retention_ms, clock_regressions
            ) VALUES (?1, 1, ?2, ?3, 0, ?4, ?5, ?6, 0, ?7, ?8, 0)"#,
            params![
                workspace_id.as_uuid().as_bytes().as_slice(),
                epoch.as_uuid().as_bytes().as_slice(),
                i64::from(CURRENT_SCHEMA_VERSION),
                head_root.as_slice(),
                secret.as_bytes().as_slice(),
                now_ms as i64,
                config.default_attempt_retention_ms as i64,
                config.default_proposal_retention_ms as i64,
            ],
        )?;

        Ok(Self {
            path,
            conn,
            settings,
            config,
            faults,
        })
    }

    /// Create a v1-schema workspace database specifically for migration upgrade fixtures.
    pub fn create_v1_fixture(
        path: impl AsRef<Path>,
        workspace_id: WorkspaceId,
        now_ms: u64,
        config: StoreConfig,
    ) -> StoreResult<Connection> {
        let path = path.as_ref();
        create_exclusive_db_file(path)?;
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        configure_and_verify_connection(&conn)?;
        apply_migrations_up_to(&mut conn, 1, now_ms, &FaultInjector::new())?;

        let epoch = Epoch::new();
        let secret = TicketSecret::generate();
        let head_root = empty_workspace_root();
        conn.execute(
            r#"INSERT INTO workspace (
                id, singleton, epoch, schema_version, head_sequence, head_root,
                ticket_signing_secret, last_issuance_ms, history_retention_sequence,
                attempt_retention_ms, proposal_retention_ms, clock_regressions
            ) VALUES (?1, 1, ?2, 1, 0, ?3, ?4, ?5, 0, ?6, ?7, 0)"#,
            params![
                workspace_id.as_uuid().as_bytes().as_slice(),
                epoch.as_uuid().as_bytes().as_slice(),
                head_root.as_slice(),
                secret.as_bytes().as_slice(),
                now_ms as i64,
                config.default_attempt_retention_ms as i64,
                config.default_proposal_retention_ms as i64,
            ],
        )?;
        Ok(conn)
    }

    /// Open an existing durable SQLite store, running checksummed migrations
    /// (with pre-migration online backup) and startup root validation.
    pub fn open(path: impl AsRef<Path>, config: StoreConfig) -> StoreResult<Self> {
        Self::open_with_faults(path, config, FaultInjector::new())
    }

    pub fn open_with_faults(
        path: impl AsRef<Path>,
        config: StoreConfig,
        faults: FaultInjector,
    ) -> StoreResult<Self> {
        let path = path.as_ref().to_path_buf();
        let mut conn = open_existing_connection(&path)?;
        let settings = configure_and_verify_connection(&conn)?;
        let existing_version = verify_existing_migrations(&conn)?;
        if existing_version == 0 {
            return Err(StoreError::Corrupt(
                "database is missing SMD schema_migrations metadata".into(),
            ));
        }

        if existing_version < CURRENT_SCHEMA_VERSION {
            if config.auto_backup_before_migration {
                let backup_path = pre_migration_backup_path(&path, existing_version);
                online_backup_connection(&conn, &backup_path)?;
            }
            let now_ms = current_unix_ms();
            apply_migrations_up_to(&mut conn, CURRENT_SCHEMA_VERSION, now_ms, &faults)?;
        }

        let store = Self {
            path,
            conn,
            settings,
            config,
            faults,
        };
        store.validate_startup_head()?;
        Ok(store)
    }

    /// Validate a backup in isolation, restore it into a fresh `dest_path` using
    /// SQLite's online backup API, and optionally start a new workspace epoch
    /// (rotating both epoch and ticket signing secret) when rolling back state.
    pub fn restore_from_backup(
        backup_path: impl AsRef<Path>,
        dest_path: impl AsRef<Path>,
        options: RestoreOptions,
        config: StoreConfig,
    ) -> StoreResult<Self> {
        let backup_path = backup_path.as_ref();
        let dest_path = dest_path.as_ref();

        // Validate backup in isolation first (STORAGE.md §10).
        let backup_store = Self::open(backup_path, config.clone())?;
        backup_store.verify_integrity()?;

        // Copy consistently into a brand-new exclusive destination file.
        online_backup_connection(&backup_store.conn, dest_path)?;
        drop(backup_store);

        let mut restored = Self::open(dest_path, config)?;
        if options.start_new_epoch {
            let new_epoch = Epoch::new();
            let new_secret = TicketSecret::generate();
            let tx = restored
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE workspace SET epoch = ?1, ticket_signing_secret = ?2 WHERE singleton = 1",
                params![
                    new_epoch.as_uuid().as_bytes().as_slice(),
                    new_secret.as_bytes().as_slice(),
                ],
            )?;
            tx.commit()?;
        }
        restored.verify_integrity()?;
        Ok(restored)
    }

    pub fn settings(&self) -> &SqliteSettings {
        &self.settings
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn faults(&self) -> &FaultInjector {
        &self.faults
    }

    /// Startup head-root and latest commit envelope check (STORAGE.md §9).
    fn validate_startup_head(&self) -> StoreResult<()> {
        let header = self.header()?;
        let max_commit_seq: Option<i64> =
            self.conn
                .query_row("SELECT MAX(sequence) FROM commits", [], |r| r.get(0))?;
        let max_commit_seq = match max_commit_seq {
            None => 0u64,
            Some(v) => u64::try_from(v)
                .map_err(|_| StoreError::Corrupt(format!("negative commit sequence {v}")))?,
        };
        if max_commit_seq != header.head_sequence.get() {
            return Err(StoreError::Corrupt(format!(
                "workspace head_sequence ({}) disagrees with commits max sequence ({max_commit_seq})",
                header.head_sequence
            )));
        }
        if header.head_sequence.get() > 0 {
            let commit = self
                .get_commit(header.head_sequence)?
                .ok_or_else(|| StoreError::Corrupt("head commit record missing".into()))?;
            if commit.new_workspace_root != header.head_root {
                return Err(StoreError::Corrupt(
                    "workspace head_root disagrees with head commit new_workspace_root".into(),
                ));
            }
        }
        Ok(())
    }

    fn load_header_and_secret(conn: &Connection) -> StoreResult<(WorkspaceHeader, TicketSecret)> {
        let mut stmt = conn.prepare(
            r#"SELECT id, epoch, schema_version, head_sequence, head_root,
                      ticket_signing_secret, last_issuance_ms, history_retention_sequence,
                      attempt_retention_ms, proposal_retention_ms, clock_regressions
               FROM workspace WHERE singleton = 1"#,
        )?;
        stmt.query_row([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Vec<u8>>(4)?,
                row.get::<_, Vec<u8>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, i64>(10)?,
            ))
        })
        .optional()?
        .ok_or_else(|| StoreError::Corrupt("workspace singleton row missing".into()))
        .and_then(
            |(
                id_b,
                epoch_b,
                schema_v,
                head_seq,
                head_root_b,
                secret_b,
                last_iss,
                hist_ret,
                att_ret,
                prop_ret,
                clk_reg,
            )| {
                let header = WorkspaceHeader {
                    id: WorkspaceId::from_uuid(bytes_to_uuid(&id_b, "workspace.id")?)?,
                    epoch: Epoch::from_uuid(bytes_to_uuid(&epoch_b, "workspace.epoch")?)?,
                    schema_version: u32::try_from(schema_v)
                        .map_err(|_| StoreError::Corrupt("invalid schema_version".into()))?,
                    head_sequence: Sequence::new(to_u64(head_seq, "head_sequence")?)?,
                    head_root: bytes_to_hash(&head_root_b, "workspace.head_root")?,
                    last_issuance_ms: to_u64(last_iss, "last_issuance_ms")?,
                    history_retention_sequence: Sequence::new(to_u64(
                        hist_ret,
                        "history_retention_sequence",
                    )?)?,
                    attempt_retention_ms: to_u64(att_ret, "attempt_retention_ms")?,
                    proposal_retention_ms: to_u64(prop_ret, "proposal_retention_ms")?,
                    clock_regressions: to_u64(clk_reg, "clock_regressions")?,
                };
                let secret = TicketSecret::from_bytes(bytes_to_hash(
                    &secret_b,
                    "workspace.ticket_signing_secret",
                )?);
                Ok((header, secret))
            },
        )
    }

    fn clamp_issuance_time_in_tx(tx: &Transaction<'_>, now_ms: u64) -> StoreResult<(u64, bool)> {
        let last_i64: i64 = tx.query_row(
            "SELECT last_issuance_ms FROM workspace WHERE singleton = 1",
            [],
            |r| r.get(0),
        )?;
        let last = to_u64(last_i64, "last_issuance_ms")?;
        if now_ms < last {
            tx.execute(
                "UPDATE workspace SET clock_regressions = clock_regressions + 1 WHERE singleton = 1",
                [],
            )?;
            Ok((last, true))
        } else if now_ms > last {
            tx.execute(
                "UPDATE workspace SET last_issuance_ms = ?1 WHERE singleton = 1",
                params![now_ms as i64],
            )?;
            Ok((now_ms, false))
        } else {
            Ok((now_ms, false))
        }
    }

    fn put_objects_in_tx(
        tx: &Transaction<'_>,
        objects: &BTreeMap<ObjectId, Object>,
    ) -> StoreResult<()> {
        let mut select_stmt = tx.prepare(
            "SELECT kind, format_version, payload, byte_length FROM objects WHERE hash = ?1",
        )?;
        let mut insert_stmt = tx.prepare(
            "INSERT INTO objects (hash, kind, format_version, payload, byte_length) VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (&id, object) in objects {
            if object.id() != id {
                return Err(StoreError::Object(ObjectError::HashMismatch));
            }
            if object.version == 0 {
                return Err(StoreError::Object(ObjectError::UnsupportedVersion));
            }
            // Validate source object structural payload sizes when kind is 0..=3.
            match object.kind {
                0 if !object.payload.is_empty() => {
                    return Err(StoreError::Object(ObjectError::Malformed));
                }
                1 if object.payload.is_empty() || object.payload.len() > 64 * 1024 => {
                    return Err(StoreError::Object(ObjectError::LimitExceeded));
                }
                2 if object.payload.len() != 72 => {
                    return Err(StoreError::Object(ObjectError::Malformed));
                }
                3 if object.payload.len() != 104 => {
                    return Err(StoreError::Object(ObjectError::Malformed));
                }
                _ => {}
            }

            let existing = select_stmt
                .query_row(params![id.as_slice()], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                })
                .optional()?;

            if let Some((ex_kind, ex_ver, ex_payload, ex_len)) = existing {
                if ex_kind != i64::from(object.kind)
                    || ex_ver != i64::from(object.version)
                    || ex_len != object.payload.len() as i64
                    || ex_payload != object.payload
                {
                    return Err(StoreError::Object(ObjectError::Collision));
                }
            } else {
                insert_stmt.execute(params![
                    id.as_slice(),
                    i64::from(object.kind),
                    i64::from(object.version),
                    object.payload.as_slice(),
                    object.payload.len() as i64,
                ])?;
            }
        }
        Ok(())
    }

    fn get_object_from_conn(conn: &Connection, id: ObjectId) -> StoreResult<Option<Object>> {
        let mut stmt = conn.prepare(
            "SELECT kind, format_version, payload, byte_length FROM objects WHERE hash = ?1",
        )?;
        let row = stmt
            .query_row(params![id.as_slice()], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .optional()?;
        let Some((kind_i, ver_i, payload, len_i)) = row else {
            return Ok(None);
        };
        let kind = u8::try_from(kind_i)
            .map_err(|_| StoreError::Corrupt(format!("invalid object kind {kind_i}")))?;
        let version = u16::try_from(ver_i)
            .map_err(|_| StoreError::Corrupt(format!("invalid object version {ver_i}")))?;
        if len_i < 0 || len_i as usize != payload.len() {
            return Err(StoreError::Corrupt(
                "stored object byte_length disagrees with payload length".into(),
            ));
        }
        let object = Object {
            kind,
            version,
            payload,
        };
        if object.id() != id {
            return Err(StoreError::Object(ObjectError::HashMismatch));
        }
        Ok(Some(object))
    }

    fn load_source_buffer_from_conn(
        conn: &Connection,
        root: ObjectId,
        limits: DecodeLimits,
    ) -> StoreResult<SourceBuffer> {
        let mut collected = BTreeMap::new();
        let mut queue = VecDeque::new();
        let mut queued = BTreeSet::new();
        queue.push_back(root);
        queued.insert(root);
        let mut total_payload = 0usize;

        while let Some(id) = queue.pop_front() {
            let object = Self::get_object_from_conn(conn, id)?
                .ok_or(StoreError::Object(ObjectError::MissingObject))?;
            if collected.len() >= limits.max_objects {
                return Err(StoreError::Object(ObjectError::LimitExceeded));
            }
            total_payload = total_payload
                .checked_add(object.payload.len())
                .filter(|n| *n <= limits.max_total_payload)
                .ok_or(StoreError::Object(ObjectError::LimitExceeded))?;

            match object.kind {
                2 if object.payload.len() == 72 => {
                    let chunk_id: ObjectId = object.payload[0..32].try_into().unwrap();
                    if queued.insert(chunk_id) {
                        queue.push_back(chunk_id);
                    }
                }
                3 if object.payload.len() == 104 => {
                    let left: ObjectId = object.payload[0..32].try_into().unwrap();
                    let right: ObjectId = object.payload[32..64].try_into().unwrap();
                    if queued.insert(left) {
                        queue.push_back(left);
                    }
                    if queued.insert(right) {
                        queue.push_back(right);
                    }
                }
                0 | 1 => {}
                _ => {}
            }
            insert_verified(&mut collected, id, object)?;
        }

        Ok(load(root, &collected, limits)?)
    }

    fn lookup_attempt_in_conn(
        conn: &Connection,
        kind: TicketKind,
        nonce: [u8; 16],
    ) -> StoreResult<Option<AttemptRecord>> {
        let mut stmt = conn.prepare(
            r#"SELECT principal, proposal_id, request_digest, terminal_result, created_at_ms, expires_at_ms
               FROM attempts WHERE ticket_kind = ?1 AND ticket_nonce = ?2"#,
        )?;
        let row = stmt
            .query_row(params![i64::from(kind.as_u8()), nonce.as_slice()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .optional()?;
        let Some((principal, prop_b, digest_b, result, created_i, expires_i)) = row else {
            return Ok(None);
        };
        let proposal_id = match prop_b {
            Some(b) => Some(ProposalId::from_uuid(bytes_to_uuid(
                &b,
                "attempts.proposal_id",
            )?)?),
            None => None,
        };
        Ok(Some(AttemptRecord {
            ticket_kind: kind,
            ticket_nonce: nonce,
            principal,
            proposal_id,
            request_digest: bytes_to_hash(&digest_b, "attempts.request_digest")?,
            terminal_result: result,
            created_at_ms: to_u64(created_i, "attempts.created_at_ms")?,
            expires_at_ms: to_u64(expires_i, "attempts.expires_at_ms")?,
        }))
    }
}

impl DurableStore for SqliteStore {
    fn header(&self) -> StoreResult<WorkspaceHeader> {
        Ok(Self::load_header_and_secret(&self.conn)?.0)
    }

    fn issue_proposal_ticket(
        &mut self,
        principal: &str,
        context_id: ContextId,
        now_ms: u64,
        ttl_ms: u64,
    ) -> StoreResult<(String, bool)> {
        validate_principal(principal)?;
        let (header, secret) = Self::load_header_and_secret(&self.conn)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (effective_now, regressed) = Self::clamp_issuance_time_in_tx(&tx, now_ms)?;
        tx.commit()?;
        let claims = TicketClaims {
            version: TICKET_VERSION,
            kind: TicketKind::Proposal,
            workspace_id: header.id,
            epoch: header.epoch,
            principal: principal.to_string(),
            subject_id: *context_id.as_uuid().as_bytes(),
            nonce: random_nonce_16(),
            issued_at_ms: effective_now,
            expires_at_ms: effective_now.saturating_add(ttl_ms),
        };
        Ok((issue_ticket(&claims, &secret)?, regressed))
    }

    fn issue_commit_ticket(
        &mut self,
        principal: &str,
        proposal_id: ProposalId,
        now_ms: u64,
        ttl_ms: u64,
    ) -> StoreResult<(String, bool)> {
        validate_principal(principal)?;
        let (header, secret) = Self::load_header_and_secret(&self.conn)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (effective_now, regressed) = Self::clamp_issuance_time_in_tx(&tx, now_ms)?;
        tx.commit()?;
        let claims = TicketClaims {
            version: TICKET_VERSION,
            kind: TicketKind::Commit,
            workspace_id: header.id,
            epoch: header.epoch,
            principal: principal.to_string(),
            subject_id: *proposal_id.as_uuid().as_bytes(),
            nonce: random_nonce_16(),
            issued_at_ms: effective_now,
            expires_at_ms: effective_now.saturating_add(ttl_ms),
        };
        Ok((issue_ticket(&claims, &secret)?, regressed))
    }

    fn put_objects(&mut self, objects: &BTreeMap<ObjectId, Object>) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        self.faults.trigger(Failpoint::BeforeObjectInsert)?;
        Self::put_objects_in_tx(&tx, objects)?;
        self.faults.trigger(Failpoint::AfterObjectInsert)?;
        self.faults.trigger(Failpoint::BeforeCommit)?;
        tx.commit()?;
        Ok(())
    }

    fn get_object(&self, id: ObjectId) -> StoreResult<Option<Object>> {
        Self::get_object_from_conn(&self.conn, id)
    }

    fn load_source_buffer(&self, root: ObjectId) -> StoreResult<SourceBuffer> {
        Self::load_source_buffer_from_conn(&self.conn, root, self.config.decode_limits)
    }

    fn retain_proposal(
        &mut self,
        request: RetainProposalRequest,
    ) -> StoreResult<RetainProposalOutcome> {
        validate_principal(&request.principal)?;
        if request.operations_json.len() > self.config.max_request_bytes {
            return Err(StoreError::LimitExceeded(
                "proposal operations exceed max_request_bytes".into(),
            ));
        }
        if request.frozen_reads_json.len() > self.config.max_request_bytes {
            return Err(StoreError::LimitExceeded(
                "proposal frozen_reads exceed max_request_bytes".into(),
            ));
        }

        let (header, secret) = Self::load_header_and_secret(&self.conn)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        // If an optional proposal_ticket was supplied, authenticate it and check
        // for a retained prior outcome BEFORE enforcing expiry (PROTOCOL.md §§4–5).
        let verified_prop_ticket = if let Some(pt) = &request.proposal_ticket {
            let claims = authenticate_ticket(
                &pt.token,
                &secret,
                TicketKind::Proposal,
                header.id,
                header.epoch,
                &request.principal,
                *pt.context_id.as_uuid().as_bytes(),
            )?;
            if let Some(existing) =
                Self::lookup_attempt_in_conn(&tx, TicketKind::Proposal, claims.nonce)?
            {
                if existing.principal != request.principal
                    || existing.request_digest != pt.request_digest
                {
                    return Err(StoreError::IdempotencyMismatch);
                }
                let mut replayed: RetainProposalOutcome =
                    serde_json::from_slice(&existing.terminal_result).map_err(|e| {
                        StoreError::Corrupt(format!("corrupt retained proposal attempt: {e}"))
                    })?;
                replayed.replayed = true;
                return Ok(replayed);
            }
            let effective_check_ms = request.now_ms.max(header.last_issuance_ms);
            let watermark = effective_check_ms.saturating_sub(header.attempt_retention_ms);
            if claims.is_expired(effective_check_ms, watermark) {
                return Err(StoreError::TicketExpired);
            }
            Some((claims, pt.request_digest))
        } else {
            None
        };

        self.faults.trigger(Failpoint::BeforeProposalWrite)?;
        let (effective_now, clock_regression) =
            Self::clamp_issuance_time_in_tx(&tx, request.now_ms)?;

        let expires_at_ms = effective_now.saturating_add(request.proposal_ttl_ms);
        let proposal = ProposalRecord {
            proposal_id: request.proposal_id,
            principal: request.principal.clone(),
            format_version: PROPOSAL_FORMAT_VERSION,
            operations_json: request.operations_json,
            frozen_reads_json: request.frozen_reads_json,
            base_epoch: request.base_epoch,
            base_sequence: request.base_sequence,
            digest: request.digest,
            status: request.status,
            created_at_ms: effective_now,
            expires_at_ms,
            parent_proposal_id: request.parent_proposal_id,
            metadata_revision: 1,
        };

        {
            let mut stmt = tx.prepare(
                r#"INSERT INTO proposals (
                    proposal_id, principal, format_version, operations_json, frozen_reads_json,
                    base_epoch, base_sequence, digest, status, created_at_ms, expires_at_ms,
                    parent_proposal_id, metadata_revision
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 1)"#,
            )?;
            let parent_bytes = proposal
                .parent_proposal_id
                .map(|p| p.as_uuid().as_bytes().to_vec());
            stmt.execute(params![
                proposal.proposal_id.as_uuid().as_bytes().as_slice(),
                proposal.principal,
                i64::from(proposal.format_version),
                proposal.operations_json.as_slice(),
                proposal.frozen_reads_json.as_slice(),
                proposal.base_epoch.as_uuid().as_bytes().as_slice(),
                proposal.base_sequence.get() as i64,
                proposal.digest.as_slice(),
                proposal.status.as_str(),
                proposal.created_at_ms as i64,
                proposal.expires_at_ms as i64,
                parent_bytes,
            ])?;
        }
        self.faults.trigger(Failpoint::AfterProposalWrite)?;

        let commit_claims = TicketClaims {
            version: TICKET_VERSION,
            kind: TicketKind::Commit,
            workspace_id: header.id,
            epoch: header.epoch,
            principal: proposal.principal.clone(),
            subject_id: *proposal.proposal_id.as_uuid().as_bytes(),
            nonce: random_nonce_16(),
            issued_at_ms: effective_now,
            expires_at_ms: effective_now.saturating_add(request.commit_ticket_ttl_ms),
        };
        let commit_ticket = issue_ticket(&commit_claims, &secret)?;

        let outcome = RetainProposalOutcome {
            proposal,
            commit_ticket,
            replayed: false,
            clock_regression,
        };

        if let Some((claims, req_digest)) = verified_prop_ticket {
            let encoded_outcome = serde_json::to_vec(&outcome)?;
            let attempt_expiry = effective_now.saturating_add(header.attempt_retention_ms);
            let mut stmt = tx.prepare(
                r#"INSERT INTO attempts (
                    ticket_kind, ticket_nonce, principal, proposal_id,
                    request_digest, terminal_result, created_at_ms, expires_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            )?;
            stmt.execute(params![
                i64::from(TicketKind::Proposal.as_u8()),
                claims.nonce.as_slice(),
                outcome.proposal.principal,
                outcome.proposal.proposal_id.as_uuid().as_bytes().as_slice(),
                req_digest.as_slice(),
                encoded_outcome.as_slice(),
                effective_now as i64,
                attempt_expiry as i64,
            ])?;
            self.faults.trigger(Failpoint::AfterAttemptInsert)?;
        }

        self.faults.trigger(Failpoint::BeforeCommit)?;
        tx.commit()?;
        self.faults.trigger(Failpoint::AfterCommitBeforeReturn)?;
        Ok(outcome)
    }

    fn get_proposal(&self, proposal_id: ProposalId) -> StoreResult<Option<ProposalRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT principal, format_version, operations_json, frozen_reads_json,
                      base_epoch, base_sequence, digest, status, created_at_ms,
                      expires_at_ms, parent_proposal_id, metadata_revision
               FROM proposals WHERE proposal_id = ?1"#,
        )?;
        let row = stmt
            .query_row(
                params![proposal_id.as_uuid().as_bytes().as_slice()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                        row.get::<_, Vec<u8>>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Vec<u8>>(6)?,
                        row.get::<_, String>(7)?,
                        row.get::<_, i64>(8)?,
                        row.get::<_, i64>(9)?,
                        row.get::<_, Option<Vec<u8>>>(10)?,
                        row.get::<_, i64>(11)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            principal,
            fmt_v,
            ops,
            reads,
            base_epoch_b,
            base_seq_i,
            digest_b,
            status_s,
            created_i,
            expires_i,
            parent_b,
            meta_rev_i,
        )) = row
        else {
            return Ok(None);
        };
        let parent_proposal_id = match parent_b {
            Some(b) => Some(ProposalId::from_uuid(bytes_to_uuid(
                &b,
                "proposals.parent_proposal_id",
            )?)?),
            None => None,
        };
        Ok(Some(ProposalRecord {
            proposal_id,
            principal,
            format_version: u16::try_from(fmt_v)
                .map_err(|_| StoreError::Corrupt("invalid proposal format_version".into()))?,
            operations_json: ops,
            frozen_reads_json: reads,
            base_epoch: Epoch::from_uuid(bytes_to_uuid(&base_epoch_b, "proposals.base_epoch")?)?,
            base_sequence: Sequence::new(to_u64(base_seq_i, "proposals.base_sequence")?)?,
            digest: bytes_to_hash(&digest_b, "proposals.digest")?,
            status: ProposalStatus::parse(&status_s)?,
            created_at_ms: to_u64(created_i, "proposals.created_at_ms")?,
            expires_at_ms: to_u64(expires_i, "proposals.expires_at_ms")?,
            parent_proposal_id,
            metadata_revision: to_u64(meta_rev_i, "proposals.metadata_revision")?,
        }))
    }

    fn update_proposal_status(
        &mut self,
        proposal_id: ProposalId,
        expected_metadata_revision: u64,
        new_status: ProposalStatus,
    ) -> StoreResult<ProposalRecord> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(String, i64)> = tx
            .query_row(
                "SELECT status, metadata_revision FROM proposals WHERE proposal_id = ?1",
                params![proposal_id.as_uuid().as_bytes().as_slice()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((status_s, rev_i)) = current else {
            return Err(StoreError::NotFound(format!(
                "proposal {proposal_id} not found"
            )));
        };
        let cur_status = ProposalStatus::parse(&status_s)?;
        if cur_status == ProposalStatus::Accepted && new_status == ProposalStatus::Abandoned {
            return Err(StoreError::Conflict(
                "accepted proposals cannot be abandoned".into(),
            ));
        }
        let cur_rev = to_u64(rev_i, "proposals.metadata_revision")?;
        if cur_rev != expected_metadata_revision {
            return Err(StoreError::Conflict(format!(
                "proposal metadata revision mismatch: expected {expected_metadata_revision}, actual {cur_rev}"
            )));
        }
        tx.execute(
            "UPDATE proposals SET status = ?1, metadata_revision = metadata_revision + 1 WHERE proposal_id = ?2",
            params![new_status.as_str(), proposal_id.as_uuid().as_bytes().as_slice()],
        )?;
        tx.commit()?;
        self.get_proposal(proposal_id)?
            .ok_or_else(|| StoreError::Corrupt("updated proposal vanished".into()))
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
    ) -> StoreResult<(Vec<u8>, bool)> {
        if new_proposal_status == ProposalStatus::Accepted {
            return Err(StoreError::Conflict(
                "use commit_batch to record accepted commits".into(),
            ));
        }
        let (header, secret) = Self::load_header_and_secret(&self.conn)?;
        let claims = authenticate_ticket(
            commit_ticket,
            &secret,
            TicketKind::Commit,
            header.id,
            header.epoch,
            principal,
            *proposal_id.as_uuid().as_bytes(),
        )?;

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(existing) = Self::lookup_attempt_in_conn(&tx, TicketKind::Commit, claims.nonce)?
        {
            if existing.principal != principal || existing.request_digest != request_digest {
                return Err(StoreError::IdempotencyMismatch);
            }
            return Ok((existing.terminal_result, true));
        }
        let effective_now = now_ms.max(header.last_issuance_ms);
        let watermark = effective_now.saturating_sub(header.attempt_retention_ms);
        if claims.is_expired(effective_now, watermark) {
            return Err(StoreError::TicketExpired);
        }

        tx.execute(
            "UPDATE proposals SET status = ?1, metadata_revision = metadata_revision + 1 WHERE proposal_id = ?2 AND status = 'retained'",
            params![new_proposal_status.as_str(), proposal_id.as_uuid().as_bytes().as_slice()],
        )?;
        tx.execute(
            r#"INSERT INTO attempts (
                ticket_kind, ticket_nonce, principal, proposal_id,
                request_digest, terminal_result, created_at_ms, expires_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            params![
                i64::from(TicketKind::Commit.as_u8()),
                claims.nonce.as_slice(),
                principal,
                proposal_id.as_uuid().as_bytes().as_slice(),
                request_digest.as_slice(),
                terminal_result.as_slice(),
                effective_now as i64,
                effective_now.saturating_add(attempt_ttl_ms) as i64,
            ],
        )?;
        self.faults.trigger(Failpoint::BeforeCommit)?;
        tx.commit()?;
        self.faults.trigger(Failpoint::AfterCommitBeforeReturn)?;
        Ok((terminal_result, false))
    }

    fn lookup_attempt(
        &self,
        kind: TicketKind,
        nonce: [u8; 16],
    ) -> StoreResult<Option<AttemptRecord>> {
        Self::lookup_attempt_in_conn(&self.conn, kind, nonce)
    }

    fn commit_batch(&mut self, entries: Vec<CommitEntry>) -> StoreResult<Vec<CommitEntryOutcome>> {
        if entries.is_empty() {
            return Err(StoreError::Conflict("commit batch cannot be empty".into()));
        }

        let (header, secret) = Self::load_header_and_secret(&self.conn)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let mut current_seq = header.head_sequence;
        let mut current_root = header.head_root;
        let mut any_committed = false;
        let mut outcomes = Vec::with_capacity(entries.len());

        for entry in entries {
            validate_principal(&entry.principal)?;

            // 1. Authenticate ticket & check prior outcome FIRST before expiry (PROTOCOL.md §5).
            let verified_ticket = if let Some(ct) = &entry.commit_ticket {
                let proposal_id = entry.proposal_id.ok_or_else(|| {
                    StoreError::InvalidTicket("commit ticket requires matching proposal_id".into())
                })?;
                let claims = authenticate_ticket(
                    &ct.token,
                    &secret,
                    TicketKind::Commit,
                    header.id,
                    header.epoch,
                    &entry.principal,
                    *proposal_id.as_uuid().as_bytes(),
                )?;
                if let Some(existing) =
                    Self::lookup_attempt_in_conn(&tx, TicketKind::Commit, claims.nonce)?
                {
                    if existing.principal != entry.principal
                        || existing.request_digest != ct.request_digest
                    {
                        return Err(StoreError::IdempotencyMismatch);
                    }
                    outcomes.push(CommitEntryOutcome::Replayed {
                        terminal_result: existing.terminal_result,
                    });
                    continue;
                }
                let effective_now = ct.now_ms.max(header.last_issuance_ms);
                let watermark = effective_now.saturating_sub(header.attempt_retention_ms);
                if claims.is_expired(effective_now, watermark) {
                    return Err(StoreError::TicketExpired);
                }
                Some((claims, ct, effective_now))
            } else {
                None
            };

            // 2. Verify head sequence & root match expected base.
            if entry.expected_head_sequence != current_seq
                || entry.expected_head_root != current_root
            {
                return Err(StoreError::Conflict(format!(
                    "head mismatch: expected ({}, {:?}), actual ({}, {:?})",
                    entry.expected_head_sequence,
                    &entry.expected_head_root[..4],
                    current_seq,
                    &current_root[..4],
                )));
            }
            let next_seq = current_seq.next()?;
            if entry.commit_envelope.sequence != next_seq
                || entry.commit_envelope.transaction_id != entry.transaction_id
                || entry.commit_envelope.prev_workspace_root != current_root
                || entry.commit_envelope.new_workspace_root != entry.new_workspace_root
            {
                return Err(StoreError::Conflict(
                    "commit envelope header disagrees with commit entry metadata".into(),
                ));
            }
            let (envelope_bytes, envelope_digest) = entry
                .commit_envelope
                .encode_and_digest(self.config.max_envelope_bytes)?;

            // 3. Persist immutable objects BEFORE referring roots in the same transaction.
            self.faults.trigger(Failpoint::BeforeObjectInsert)?;
            Self::put_objects_in_tx(&tx, &entry.new_objects)?;
            self.faults.trigger(Failpoint::AfterObjectInsert)?;

            // 4. Insert commit record.
            {
                let mut stmt = tx.prepare(
                    r#"INSERT INTO commits (
                        sequence, transaction_id, principal, proposal_id,
                        prev_workspace_root, new_workspace_root,
                        commit_envelope, envelope_digest, timestamp_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"#,
                )?;
                let prop_bytes = entry.proposal_id.map(|p| p.as_uuid().as_bytes().to_vec());
                stmt.execute(params![
                    next_seq.get() as i64,
                    entry.transaction_id.as_uuid().as_bytes().as_slice(),
                    entry.principal,
                    prop_bytes,
                    current_root.as_slice(),
                    entry.new_workspace_root.as_slice(),
                    envelope_bytes.as_slice(),
                    envelope_digest.as_slice(),
                    entry.timestamp_ms as i64,
                ])?;
            }

            // 5. Insert document_versions and atomically update documents_current.
            {
                let mut dv_stmt = tx.prepare(
                    r#"INSERT INTO document_versions (
                        document_id, sequence, path, path_key, deleted, dialect,
                        source_root, block_checkpoint_id, source_revision,
                        path_revision, references_revision
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"#,
                )?;
                let mut dc_stmt = tx.prepare(
                    r#"INSERT INTO documents_current (
                        document_id, latest_sequence, path, path_key, deleted, dialect,
                        source_root, block_checkpoint_id, source_revision,
                        path_revision, references_revision
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                    ON CONFLICT(document_id) DO UPDATE SET
                        latest_sequence = excluded.latest_sequence,
                        path = excluded.path,
                        path_key = excluded.path_key,
                        deleted = excluded.deleted,
                        dialect = excluded.dialect,
                        source_root = excluded.source_root,
                        block_checkpoint_id = excluded.block_checkpoint_id,
                        source_revision = excluded.source_revision,
                        path_revision = excluded.path_revision,
                        references_revision = excluded.references_revision"#,
                )?;
                for dv in &entry.document_versions {
                    if dv.sequence != next_seq {
                        return Err(StoreError::Conflict(format!(
                            "document version sequence {} != commit sequence {next_seq}",
                            dv.sequence
                        )));
                    }
                    let chk_bytes = dv.block_checkpoint_id.map(|u| u.as_bytes().to_vec());
                    let dialect_str = dialect_to_str(dv.dialect);
                    dv_stmt.execute(params![
                        dv.document_id.as_uuid().as_bytes().as_slice(),
                        dv.sequence.get() as i64,
                        dv.path.as_str(),
                        dv.path_key,
                        i64::from(dv.deleted),
                        dialect_str,
                        dv.source_root.as_slice(),
                        chk_bytes.as_deref(),
                        dv.source_revision.get() as i64,
                        dv.path_revision.get() as i64,
                        dv.references_revision.get() as i64,
                    ])?;
                    dc_stmt.execute(params![
                        dv.document_id.as_uuid().as_bytes().as_slice(),
                        dv.sequence.get() as i64,
                        dv.path.as_str(),
                        dv.path_key,
                        i64::from(dv.deleted),
                        dialect_str,
                        dv.source_root.as_slice(),
                        chk_bytes.as_deref(),
                        dv.source_revision.get() as i64,
                        dv.path_revision.get() as i64,
                        dv.references_revision.get() as i64,
                    ])?;
                }
            }
            self.faults.trigger(Failpoint::AfterVersionInsert)?;

            // 6. Upsert identity_current and insert identity_deltas.
            {
                let mut id_stmt = tx.prepare(
                    r#"INSERT INTO identity_current (
                        object_id, document_id, live, kind, created_sequence,
                        deleted_sequence, source_revision, placement_revision, section_revision
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                    ON CONFLICT(object_id) DO UPDATE SET
                        document_id = excluded.document_id,
                        live = excluded.live,
                        kind = excluded.kind,
                        deleted_sequence = excluded.deleted_sequence,
                        source_revision = excluded.source_revision,
                        placement_revision = excluded.placement_revision,
                        section_revision = excluded.section_revision"#,
                )?;
                for id_rec in &entry.identity_updates {
                    id_stmt.execute(params![
                        id_rec.object_id.as_uuid().as_bytes().as_slice(),
                        id_rec.document_id.as_uuid().as_bytes().as_slice(),
                        i64::from(id_rec.live),
                        id_rec.kind,
                        id_rec.created_sequence.get() as i64,
                        id_rec.deleted_sequence.map(|s| s.get() as i64),
                        id_rec.source_revision.get() as i64,
                        id_rec.placement_revision.get() as i64,
                        id_rec.section_revision.get() as i64,
                    ])?;
                }

                let mut delta_stmt = tx.prepare(
                    r#"INSERT INTO identity_deltas (sequence, object_id, document_id, delta_json)
                       VALUES (?1, ?2, ?3, ?4)"#,
                )?;
                for delta in &entry.identity_deltas {
                    if delta.sequence != next_seq {
                        return Err(StoreError::Conflict(format!(
                            "identity delta sequence {} != commit sequence {next_seq}",
                            delta.sequence
                        )));
                    }
                    let delta_bytes = serde_json::to_vec(delta)?;
                    delta_stmt.execute(params![
                        delta.sequence.get() as i64,
                        delta.object_id.as_uuid().as_bytes().as_slice(),
                        delta.document_id.as_uuid().as_bytes().as_slice(),
                        delta_bytes.as_slice(),
                    ])?;
                }
            }
            self.faults.trigger(Failpoint::AfterIdentityInsert)?;

            // 7. Mark proposal accepted (if associated with one).
            if let Some(pid) = entry.proposal_id {
                let mut prop_stmt = tx.prepare(
                    "UPDATE proposals SET status = 'accepted', metadata_revision = metadata_revision + 1 WHERE proposal_id = ?1",
                )?;
                prop_stmt.execute(params![pid.as_uuid().as_bytes().as_slice()])?;
            }

            // 8. Upsert projection intents.
            for intent in &entry.projection_intents {
                upsert_projection_intent_in_tx(&tx, intent)?;
            }

            // 9. Persist idempotent commit attempt outcome.
            if let Some((claims, ct, effective_now)) = verified_ticket {
                let mut att_stmt = tx.prepare(
                    r#"INSERT INTO attempts (
                        ticket_kind, ticket_nonce, principal, proposal_id,
                        request_digest, terminal_result, created_at_ms, expires_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
                )?;
                att_stmt.execute(params![
                    i64::from(TicketKind::Commit.as_u8()),
                    claims.nonce.as_slice(),
                    entry.principal,
                    entry.proposal_id.map(|p| p.as_uuid().as_bytes().to_vec()),
                    ct.request_digest.as_slice(),
                    ct.terminal_result.as_slice(),
                    effective_now as i64,
                    effective_now.saturating_add(ct.attempt_ttl_ms) as i64,
                ])?;
                self.faults.trigger(Failpoint::AfterAttemptInsert)?;
            }

            current_seq = next_seq;
            current_root = entry.new_workspace_root;
            any_committed = true;
            outcomes.push(CommitEntryOutcome::Committed {
                sequence: next_seq,
                transaction_id: entry.transaction_id,
                new_workspace_root: entry.new_workspace_root,
            });
        }

        if any_committed {
            let mut ws_stmt = tx.prepare(
                "UPDATE workspace SET head_sequence = ?1, head_root = ?2 WHERE singleton = 1",
            )?;
            ws_stmt.execute(params![current_seq.get() as i64, current_root.as_slice()])?;
        }

        self.faults.trigger(Failpoint::BeforeCommit)?;
        tx.commit()?;
        self.faults.trigger(Failpoint::AfterCommitBeforeReturn)?;
        Ok(outcomes)
    }

    fn get_commit(&self, sequence: Sequence) -> StoreResult<Option<CommitRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT transaction_id, principal, proposal_id, prev_workspace_root,
                      new_workspace_root, commit_envelope, envelope_digest, timestamp_ms
               FROM commits WHERE sequence = ?1"#,
        )?;
        let row = stmt
            .query_row(params![sequence.get() as i64], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<Vec<u8>>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                    row.get::<_, Vec<u8>>(4)?,
                    row.get::<_, Vec<u8>>(5)?,
                    row.get::<_, Vec<u8>>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })
            .optional()?;
        let Some((
            tx_id_b,
            principal,
            prop_b,
            prev_root_b,
            new_root_b,
            env_bytes,
            env_digest_b,
            ts_i,
        )) = row
        else {
            return Ok(None);
        };
        let envelope_digest = bytes_to_hash(&env_digest_b, "commits.envelope_digest")?;
        let envelope = CommitEnvelope::decode_verified(
            &env_bytes,
            envelope_digest,
            self.config.max_envelope_bytes,
        )?;
        let proposal_id = match prop_b {
            Some(b) => Some(ProposalId::from_uuid(bytes_to_uuid(
                &b,
                "commits.proposal_id",
            )?)?),
            None => None,
        };
        Ok(Some(CommitRecord {
            sequence,
            transaction_id: TransactionId::from_uuid(bytes_to_uuid(
                &tx_id_b,
                "commits.transaction_id",
            )?)?,
            principal,
            proposal_id,
            prev_workspace_root: bytes_to_hash(&prev_root_b, "commits.prev_workspace_root")?,
            new_workspace_root: bytes_to_hash(&new_root_b, "commits.new_workspace_root")?,
            envelope,
            envelope_digest,
            timestamp_ms: to_u64(ts_i, "commits.timestamp_ms")?,
        }))
    }

    fn get_document_current(
        &self,
        document_id: DocumentId,
    ) -> StoreResult<Option<DocumentVersionRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT latest_sequence, path, path_key, deleted, dialect, source_root,
                      block_checkpoint_id, source_revision, path_revision, references_revision
               FROM documents_current WHERE document_id = ?1"#,
        )?;
        let row = stmt
            .query_row(
                params![document_id.as_uuid().as_bytes().as_slice()],
                decode_doc_version_row,
            )
            .optional()?;
        row.map(|r| finish_doc_version(document_id, r)).transpose()
    }

    fn list_documents_current(
        &self,
        include_deleted: bool,
    ) -> StoreResult<Vec<DocumentVersionRecord>> {
        let sql = if include_deleted {
            r#"SELECT document_id, latest_sequence, path, path_key, deleted, dialect, source_root,
                      block_checkpoint_id, source_revision, path_revision, references_revision
               FROM documents_current ORDER BY path_key ASC"#
        } else {
            r#"SELECT document_id, latest_sequence, path, path_key, deleted, dialect, source_root,
                      block_checkpoint_id, source_revision, path_revision, references_revision
               FROM documents_current WHERE deleted = 0 ORDER BY path_key ASC"#
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                (
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Vec<u8>>(6)?,
                    row.get::<_, Option<Vec<u8>>>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, i64>(10)?,
                ),
            ))
        })?;
        let mut out = Vec::new();
        for item in rows {
            let (doc_b, tuple) = item?;
            let doc_id = DocumentId::from_uuid(bytes_to_uuid(&doc_b, "documents_current.id")?)?;
            out.push(finish_doc_version(doc_id, tuple)?);
        }
        Ok(out)
    }

    fn get_document_at(
        &self,
        document_id: DocumentId,
        sequence: Sequence,
    ) -> StoreResult<Option<DocumentVersionRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT sequence, path, path_key, deleted, dialect, source_root,
                      block_checkpoint_id, source_revision, path_revision, references_revision
               FROM document_versions
               WHERE document_id = ?1 AND sequence <= ?2
               ORDER BY sequence DESC LIMIT 1"#,
        )?;
        let row = stmt
            .query_row(
                params![
                    document_id.as_uuid().as_bytes().as_slice(),
                    sequence.get() as i64
                ],
                decode_doc_version_row,
            )
            .optional()?;
        row.map(|r| finish_doc_version(document_id, r)).transpose()
    }

    fn get_identity_current(&self, object_id: BlockId) -> StoreResult<Option<IdentityRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT document_id, live, kind, created_sequence, deleted_sequence,
                      source_revision, placement_revision, section_revision
               FROM identity_current WHERE object_id = ?1"#,
        )?;
        let row = stmt
            .query_row(params![object_id.as_uuid().as_bytes().as_slice()], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })
            .optional()?;
        row.map(|tuple| finish_identity_record(object_id, tuple))
            .transpose()
    }

    fn list_identities_for_document(
        &self,
        document_id: DocumentId,
        include_tombstones: bool,
    ) -> StoreResult<Vec<IdentityRecord>> {
        let sql = if include_tombstones {
            r#"SELECT object_id, document_id, live, kind, created_sequence, deleted_sequence,
                      source_revision, placement_revision, section_revision
               FROM identity_current WHERE document_id = ?1 ORDER BY created_sequence ASC"#
        } else {
            r#"SELECT object_id, document_id, live, kind, created_sequence, deleted_sequence,
                      source_revision, placement_revision, section_revision
               FROM identity_current WHERE document_id = ?1 AND live = 1 ORDER BY created_sequence ASC"#
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(
            params![document_id.as_uuid().as_bytes().as_slice()],
            |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    (
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, Option<i64>>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, i64>(8)?,
                    ),
                ))
            },
        )?;
        let mut out = Vec::new();
        for item in rows {
            let (obj_b, tuple) = item?;
            let obj_id = BlockId::from_uuid(bytes_to_uuid(&obj_b, "identity_current.object_id")?)?;
            out.push(finish_identity_record(obj_id, tuple)?);
        }
        Ok(out)
    }

    fn write_document_checkpoint(
        &mut self,
        payload: &DocumentCheckpointPayload,
        workspace_root: ObjectId,
        now_ms: u64,
    ) -> StoreResult<CheckpointRecord> {
        let (encoded, digest) = payload.encode_and_digest(self.config.max_checkpoint_bytes)?;
        let checkpoint_id = Uuid::new_v4();

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Verify that the referenced document version exists and matches source_root.
        let dv_root: Option<Vec<u8>> = tx
            .query_row(
                "SELECT source_root FROM document_versions WHERE document_id = ?1 AND sequence <= ?2 ORDER BY sequence DESC LIMIT 1",
                params![
                    payload.document_id.as_uuid().as_bytes().as_slice(),
                    payload.sequence.get() as i64
                ],
                |r| r.get(0),
            )
            .optional()?;
        let Some(dv_root) = dv_root else {
            return Err(StoreError::NotFound(format!(
                "document {} has no version at or before sequence {}",
                payload.document_id, payload.sequence
            )));
        };
        if dv_root.as_slice() != payload.source_root.as_slice() {
            return Err(StoreError::Conflict(
                "checkpoint source_root does not match persisted document version".into(),
            ));
        }

        // Insert incomplete first, trigger fault hook, then mark complete atomically.
        tx.execute(
            r#"INSERT INTO checkpoints (
                checkpoint_id, workspace_sequence, workspace_root, document_id,
                format_version, parser_version, payload, digest, complete, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9)"#,
            params![
                checkpoint_id.as_bytes().as_slice(),
                payload.sequence.get() as i64,
                workspace_root.as_slice(),
                payload.document_id.as_uuid().as_bytes().as_slice(),
                i64::from(CHECKPOINT_FORMAT_VERSION),
                payload.parser_version,
                encoded.as_slice(),
                digest.as_slice(),
                now_ms as i64,
            ],
        )?;
        self.faults.trigger(Failpoint::BeforeCheckpointComplete)?;
        tx.execute(
            "UPDATE checkpoints SET complete = 1 WHERE checkpoint_id = ?1",
            params![checkpoint_id.as_bytes().as_slice()],
        )?;
        tx.execute(
            "UPDATE document_versions SET block_checkpoint_id = ?1 WHERE document_id = ?2 AND sequence = ?3",
            params![
                checkpoint_id.as_bytes().as_slice(),
                payload.document_id.as_uuid().as_bytes().as_slice(),
                payload.sequence.get() as i64,
            ],
        )?;
        tx.execute(
            "UPDATE documents_current SET block_checkpoint_id = ?1 WHERE document_id = ?2 AND latest_sequence = ?3",
            params![
                checkpoint_id.as_bytes().as_slice(),
                payload.document_id.as_uuid().as_bytes().as_slice(),
                payload.sequence.get() as i64,
            ],
        )?;
        self.faults.trigger(Failpoint::BeforeCommit)?;
        tx.commit()?;

        Ok(CheckpointRecord {
            checkpoint_id,
            workspace_sequence: payload.sequence,
            workspace_root,
            document_id: Some(payload.document_id),
            format_version: CHECKPOINT_FORMAT_VERSION,
            parser_version: payload.parser_version.clone(),
            payload: encoded,
            digest,
            complete: true,
            created_at_ms: now_ms,
        })
    }

    fn load_latest_checkpoint(
        &self,
        document_id: DocumentId,
        max_sequence: Sequence,
    ) -> StoreResult<Option<(CheckpointRecord, DocumentCheckpointPayload)>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT checkpoint_id, workspace_sequence, workspace_root, format_version,
                      parser_version, payload, digest, created_at_ms
               FROM checkpoints
               WHERE document_id = ?1 AND workspace_sequence <= ?2 AND complete = 1
               ORDER BY workspace_sequence DESC, created_at_ms DESC LIMIT 1"#,
        )?;
        let row = stmt
            .query_row(
                params![
                    document_id.as_uuid().as_bytes().as_slice(),
                    max_sequence.get() as i64
                ],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Vec<u8>>(5)?,
                        row.get::<_, Vec<u8>>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((id_b, seq_i, ws_root_b, fmt_i, parser_v, payload_b, digest_b, created_i)) = row
        else {
            return Ok(None);
        };
        let digest = bytes_to_hash(&digest_b, "checkpoints.digest")?;
        let parsed = DocumentCheckpointPayload::decode_verified(
            &payload_b,
            digest,
            self.config.max_checkpoint_bytes,
        )?;
        let record = CheckpointRecord {
            checkpoint_id: bytes_to_uuid(&id_b, "checkpoints.checkpoint_id")?,
            workspace_sequence: Sequence::new(to_u64(seq_i, "checkpoints.workspace_sequence")?)?,
            workspace_root: bytes_to_hash(&ws_root_b, "checkpoints.workspace_root")?,
            document_id: Some(document_id),
            format_version: u16::try_from(fmt_i)
                .map_err(|_| StoreError::Corrupt("invalid checkpoint format_version".into()))?,
            parser_version: parser_v,
            payload: payload_b,
            digest,
            complete: true,
            created_at_ms: to_u64(created_i, "checkpoints.created_at_ms")?,
        };
        Ok(Some((record, parsed)))
    }

    fn replay_document_identities(
        &self,
        document_id: DocumentId,
        target_sequence: Sequence,
        allow_older_fallback: bool,
    ) -> StoreResult<ReplayedDocumentState> {
        let doc_ver = self
            .get_document_at(document_id, target_sequence)?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "document {document_id} not found at sequence {target_sequence}"
                ))
            })?;
        let final_source = self.load_source_buffer(doc_ver.source_root)?;

        // Gather candidate complete checkpoints newest-first.
        let mut chk_stmt = self.conn.prepare(
            r#"SELECT checkpoint_id, workspace_sequence, payload, digest
               FROM checkpoints
               WHERE document_id = ?1 AND workspace_sequence <= ?2 AND complete = 1
               ORDER BY workspace_sequence DESC, created_at_ms DESC"#,
        )?;
        type CandidateRow = (Vec<u8>, i64, Vec<u8>, Vec<u8>);
        let candidates: Vec<CandidateRow> = chk_stmt
            .query_map(
                params![
                    document_id.as_uuid().as_bytes().as_slice(),
                    doc_ver.sequence.get() as i64
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;

        if candidates.is_empty() {
            return Err(StoreError::NotFound(format!(
                "no complete checkpoint for document {document_id} at or before sequence {}",
                doc_ver.sequence
            )));
        }

        let mut selected_payload: Option<DocumentCheckpointPayload> = None;
        let mut last_err: Option<StoreError> = None;
        for (_id_b, _seq_i, payload_b, digest_b) in candidates {
            let decoded = bytes_to_hash(&digest_b, "checkpoints.digest").and_then(|digest| {
                DocumentCheckpointPayload::decode_verified(
                    &payload_b,
                    digest,
                    self.config.max_checkpoint_bytes,
                )
            });
            match decoded {
                Ok(parsed) => {
                    // Also check that the checkpoint's source_root matches the document's version at that sequence.
                    let at_chk = self.get_document_at(document_id, parsed.sequence)?;
                    if at_chk.is_some_and(|v| v.source_root == parsed.source_root) {
                        selected_payload = Some(parsed);
                        break;
                    }
                    let err = StoreError::Corrupt(
                        "checkpoint source_root disagrees with document history".into(),
                    );
                    if !allow_older_fallback {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
                Err(err) => {
                    if !allow_older_fallback {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
        let checkpoint = selected_payload.ok_or_else(|| {
            last_err.unwrap_or_else(|| {
                StoreError::Corrupt("no valid checkpoint available for replay".into())
            })
        })?;

        // Load intervening commits and identity deltas for (checkpoint.sequence, doc_ver.sequence].
        let mut seq_stmt = self.conn.prepare(
            r#"SELECT sequence FROM commits
               WHERE sequence > ?1 AND sequence <= ?2
               ORDER BY sequence ASC"#,
        )?;
        let commit_seqs: Vec<i64> = seq_stmt
            .query_map(
                params![
                    checkpoint.sequence.get() as i64,
                    doc_ver.sequence.get() as i64
                ],
                |r| r.get(0),
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let mut delta_stmt = self.conn.prepare(
            r#"SELECT delta_json FROM identity_deltas
               WHERE sequence = ?1 AND document_id = ?2
               ORDER BY object_id ASC"#,
        )?;

        let mut steps = Vec::new();
        for seq_i in commit_seqs {
            let seq = Sequence::new(to_u64(seq_i, "commits.sequence")?)?;
            let commit = self
                .get_commit(seq)?
                .ok_or_else(|| StoreError::Corrupt(format!("missing commit {seq}")))?;
            let splices: Vec<_> = commit
                .envelope
                .touched_documents
                .iter()
                .filter(|d| d.document_id == document_id)
                .flat_map(|d| d.splices.clone())
                .collect();
            let raw_deltas: Vec<Vec<u8>> = delta_stmt
                .query_map(
                    params![seq_i, document_id.as_uuid().as_bytes().as_slice()],
                    |r| r.get(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let mut deltas = Vec::with_capacity(raw_deltas.len());
            for bytes in raw_deltas {
                let d: IdentityDelta = serde_json::from_slice(&bytes)
                    .map_err(|e| StoreError::Corrupt(format!("malformed identity delta: {e}")))?;
                deltas.push(d);
            }
            if !splices.is_empty() || !deltas.is_empty() {
                steps.push((seq, splices, deltas));
            }
        }

        replay_from_checkpoint(
            document_id,
            doc_ver.sequence,
            doc_ver.source_root,
            final_source,
            &checkpoint,
            &steps,
        )
    }

    fn upsert_projection_intent(&mut self, intent: &ProjectionIntentRecord) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        upsert_projection_intent_in_tx(&tx, intent)?;
        tx.commit()?;
        Ok(())
    }

    fn get_projection_intent(
        &self,
        document_id: DocumentId,
    ) -> StoreResult<Option<ProjectionIntentRecord>> {
        let mut stmt = self.conn.prepare(
            r#"SELECT desired_sequence, desired_path, desired_deleted,
                      prior_sequence, prior_path, prior_digest,
                      status, observed_conflict_id, error_detail
               FROM projection_intents WHERE document_id = ?1"#,
        )?;
        let row = stmt
            .query_row(
                params![document_id.as_uuid().as_bytes().as_slice()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<Vec<u8>>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<Vec<u8>>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            des_seq,
            des_path,
            des_del,
            prior_seq,
            prior_path,
            prior_digest_b,
            status_s,
            conflict_b,
            err_detail,
        )) = row
        else {
            return Ok(None);
        };
        Ok(Some(ProjectionIntentRecord {
            document_id,
            desired_sequence: Sequence::new(to_u64(des_seq, "desired_sequence")?)?,
            desired_path: RelativePath::new(des_path)?,
            desired_deleted: des_del != 0,
            prior_sequence: match prior_seq {
                Some(v) => Some(Sequence::new(to_u64(v, "prior_sequence")?)?),
                None => None,
            },
            prior_path: match prior_path {
                Some(p) => Some(RelativePath::new(p)?),
                None => None,
            },
            prior_digest: match prior_digest_b {
                Some(b) => Some(bytes_to_hash(&b, "prior_digest")?),
                None => None,
            },
            status: ProjectionStatus::parse(&status_s)?,
            observed_conflict_id: match conflict_b {
                Some(b) => Some(bytes_to_uuid(&b, "observed_conflict_id")?),
                None => None,
            },
            error_detail: err_detail,
        }))
    }

    fn put_file_observation(&mut self, obs: &FileObservationRecord) -> StoreResult<()> {
        let mut stmt = self.conn.prepare(
            r#"INSERT INTO file_observations (
                observation_id, path, object_root, observed_digest, stat_json,
                known_base_sequence, retained_proposal_id, expires_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
        )?;
        let prop_bytes = obs
            .retained_proposal_id
            .map(|p| p.as_uuid().as_bytes().to_vec());
        stmt.execute(params![
            obs.observation_id.as_bytes().as_slice(),
            obs.path.as_str(),
            obs.object_root.as_slice(),
            obs.observed_digest.as_slice(),
            obs.stat_json.as_slice(),
            obs.known_base_sequence.map(|s| s.get() as i64),
            prop_bytes,
            obs.expires_at_ms as i64,
        ])?;
        Ok(())
    }

    fn add_pin(&mut self, pin: &PinRecord) -> StoreResult<()> {
        validate_principal(&pin.principal)?;
        let mut stmt = self.conn.prepare(
            r#"INSERT INTO pins (pin_id, target_kind, target_id, principal, reason, expires_at_ms, quota_bytes)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"#,
        )?;
        stmt.execute(params![
            pin.pin_id.as_bytes().as_slice(),
            pin.target.kind_str(),
            pin.target.id_bytes(),
            pin.principal,
            pin.reason,
            pin.expires_at_ms.map(|v| v as i64),
            pin.quota_bytes as i64,
        ])?;
        Ok(())
    }

    fn remove_pin(&mut self, pin_id: Uuid) -> StoreResult<bool> {
        let mut stmt = self.conn.prepare("DELETE FROM pins WHERE pin_id = ?1")?;
        let removed = stmt.execute(params![pin_id.as_bytes().as_slice()])?;
        Ok(removed > 0)
    }

    fn put_derived(&mut self, record: &DerivedRecord) -> StoreResult<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            r#"INSERT INTO derived (
                artifact_id, version, generator, config_digest, input_tokens_json,
                output_object, freshness_json, created_sequence
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"#,
            params![
                record.artifact_id.as_bytes().as_slice(),
                record.version as i64,
                record.generator,
                record.config_digest.as_slice(),
                record.input_tokens_json.as_slice(),
                record.output_object.as_slice(),
                record.freshness_json.as_slice(),
                record.created_sequence.get() as i64,
            ],
        )?;
        {
            let mut dep_stmt = tx.prepare(
                "INSERT INTO derived_dependencies (artifact_id, version, target_id) VALUES (?1, ?2, ?3)",
            )?;
            for target in &record.dependency_targets {
                dep_stmt.execute(params![
                    record.artifact_id.as_bytes().as_slice(),
                    record.version as i64,
                    target,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn upsert_index_state(&mut self, state: &IndexStateRecord) -> StoreResult<()> {
        let mut stmt = self.conn.prepare(
            r#"INSERT INTO index_state (index_id, covered_sequence, covered_root, generation, status)
               VALUES (?1, ?2, ?3, ?4, ?5)
               ON CONFLICT(index_id) DO UPDATE SET
                   covered_sequence = excluded.covered_sequence,
                   covered_root = excluded.covered_root,
                   generation = excluded.generation,
                   status = excluded.status"#,
        )?;
        stmt.execute(params![
            state.index_id,
            state.covered_sequence.get() as i64,
            state.covered_root.as_slice(),
            state.generation as i64,
            state.status,
        ])?;
        Ok(())
    }

    fn set_history_retention_sequence(&mut self, sequence: Sequence) -> StoreResult<()> {
        let header = self.header()?;
        if sequence > header.head_sequence {
            return Err(StoreError::Conflict(
                "history retention sequence cannot exceed head_sequence".into(),
            ));
        }
        self.conn.execute(
            "UPDATE workspace SET history_retention_sequence = ?1 WHERE singleton = 1",
            params![sequence.get() as i64],
        )?;
        Ok(())
    }

    fn wal_checkpoint_passive(&mut self) -> StoreResult<WalCheckpointReport> {
        let (busy, log_frames, checkpointed_frames): (i64, i64, i64) =
            self.conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
        Ok(WalCheckpointReport {
            busy: busy != 0,
            log_frames,
            checkpointed_frames,
        })
    }

    fn backup_to(&self, dest: &Path) -> StoreResult<BackupReport> {
        online_backup_connection(&self.conn, dest)?;
        let verified_store = Self::open(dest, self.config.clone())?;
        let report = verified_store.verify_integrity()?;
        Ok(BackupReport {
            workspace_id: report.workspace_id,
            epoch: report.epoch,
            schema_version: report.schema_version,
            head_sequence: report.head_sequence,
            head_root: report.head_root,
            sqlite_version: verified_store.settings.sqlite_version.clone(),
            verified_objects: report.objects_checked,
            verified_commits: report.commits_checked,
        })
    }

    fn verify_integrity(&self) -> StoreResult<IntegrityReport> {
        // 1. SQLite B-tree integrity check.
        let integrity: String = self
            .conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(StoreError::Corrupt(format!(
                "SQLite PRAGMA integrity_check failed: {integrity}"
            )));
        }

        // 2. Foreign key check.
        let mut fk_stmt = self.conn.prepare("PRAGMA foreign_key_check")?;
        let fk_violations = fk_stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .count();
        drop(fk_stmt);
        if fk_violations > 0 {
            return Err(StoreError::Corrupt(format!(
                "SQLite foreign_key_check reported {fk_violations} violation(s)"
            )));
        }

        // 3. Schema migrations checksum check.
        verify_existing_migrations(&self.conn)?;

        // 4. Workspace header & secret check.
        let (header, _secret) = Self::load_header_and_secret(&self.conn)?;

        // 5. Verify every stored object's hash and byte_length.
        let mut obj_stmt = self
            .conn
            .prepare("SELECT hash, kind, format_version, payload, byte_length FROM objects")?;
        let mut objects_checked = 0usize;
        let obj_rows = obj_stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, i64>(4)?,
            ))
        })?;
        for row in obj_rows {
            let (hash_b, kind_i, ver_i, payload, len_i) = row?;
            let id = bytes_to_hash(&hash_b, "objects.hash")?;
            let kind = u8::try_from(kind_i)
                .map_err(|_| StoreError::Corrupt("invalid object kind".into()))?;
            let version = u16::try_from(ver_i)
                .map_err(|_| StoreError::Corrupt("invalid object version".into()))?;
            if len_i < 0 || len_i as usize != payload.len() {
                return Err(StoreError::Corrupt("object byte_length mismatch".into()));
            }
            let obj = Object {
                kind,
                version,
                payload,
            };
            if obj.id() != id {
                return Err(StoreError::Object(ObjectError::HashMismatch));
            }
            objects_checked += 1;
        }
        drop(obj_stmt);

        // 6. Verify commit sequence contiguity, root chaining, and envelope digests.
        let mut expected_prev_root = empty_workspace_root();
        let mut commits_checked = 0usize;
        for seq_num in 1..=header.head_sequence.get() {
            let seq = Sequence::new(seq_num)?;
            let commit = self
                .get_commit(seq)?
                .ok_or_else(|| StoreError::Corrupt(format!("missing commit at sequence {seq}")))?;
            if commit.prev_workspace_root != expected_prev_root {
                return Err(StoreError::Corrupt(format!(
                    "broken workspace root chain at sequence {seq}"
                )));
            }
            expected_prev_root = commit.new_workspace_root;
            commits_checked += 1;
        }
        let total_commits: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM commits", [], |r| r.get(0))?;
        if total_commits as usize != commits_checked {
            return Err(StoreError::Corrupt(format!(
                "commit count ({total_commits}) disagrees with head_sequence ({})",
                header.head_sequence
            )));
        }
        if expected_prev_root != header.head_root {
            return Err(StoreError::Corrupt(
                "workspace head_root disagrees with verified commit chain".into(),
            ));
        }

        // 7. Verify all document_versions source_roots decode as valid SourceBuffers.
        let mut dv_stmt = self
            .conn
            .prepare("SELECT DISTINCT source_root FROM document_versions")?;
        let roots: Vec<Vec<u8>> = dv_stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(dv_stmt);
        let mut document_versions_checked = 0usize;
        for root_b in roots {
            let root = bytes_to_hash(&root_b, "document_versions.source_root")?;
            self.load_source_buffer(root)?;
            document_versions_checked += 1;
        }

        // 8. Verify all complete checkpoints.
        let mut chk_stmt = self
            .conn
            .prepare("SELECT payload, digest FROM checkpoints WHERE complete = 1")?;
        let chks: Vec<(Vec<u8>, Vec<u8>)> = chk_stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(chk_stmt);
        let mut checkpoints_checked = 0usize;
        for (payload_b, digest_b) in chks {
            let digest = bytes_to_hash(&digest_b, "checkpoints.digest")?;
            DocumentCheckpointPayload::decode_verified(
                &payload_b,
                digest,
                self.config.max_checkpoint_bytes,
            )?;
            checkpoints_checked += 1;
        }

        Ok(IntegrityReport {
            sqlite_integrity_ok: true,
            foreign_keys_ok: true,
            workspace_id: header.id,
            epoch: header.epoch,
            schema_version: header.schema_version,
            head_sequence: header.head_sequence,
            head_root: header.head_root,
            objects_checked,
            commits_checked,
            document_versions_checked,
            checkpoints_checked,
        })
    }

    fn collect_garbage(&mut self, now_ms: u64, batch_limit: usize) -> StoreResult<GcReport> {
        let header = self.header()?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        // Gather strong reachability roots (STORAGE.md §10).
        let mut live_roots = BTreeSet::<ObjectId>::new();

        // a) All current document roots.
        {
            let mut s = tx.prepare("SELECT source_root FROM documents_current")?;
            for row in s.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
                live_roots.insert(bytes_to_hash(&row?, "documents_current.source_root")?);
            }
        }
        // b) Historical document versions within retention horizon.
        {
            let mut s =
                tx.prepare("SELECT source_root FROM document_versions WHERE sequence >= ?1")?;
            for row in s.query_map(
                params![header.history_retention_sequence.get() as i64],
                |r| r.get::<_, Vec<u8>>(0),
            )? {
                live_roots.insert(bytes_to_hash(&row?, "document_versions.source_root")?);
            }
        }
        // c) Document versions backing active retained proposals.
        {
            let mut s = tx.prepare(
                r#"SELECT DISTINCT dv.source_root
                   FROM proposals p
                   JOIN document_versions dv ON dv.sequence <= p.base_sequence
                   WHERE p.status = 'retained' AND p.expires_at_ms > ?1"#,
            )?;
            for row in s.query_map(params![now_ms as i64], |r| r.get::<_, Vec<u8>>(0))? {
                live_roots.insert(bytes_to_hash(&row?, "proposal_base.source_root")?);
            }
        }
        // d) Complete checkpoints' referenced source roots.
        {
            let mut s = tx.prepare("SELECT payload, digest FROM checkpoints WHERE complete = 1")?;
            for row in s.query_map([], |r| {
                Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?))
            })? {
                let (payload_b, digest_b) = row?;
                if let Ok(digest) = bytes_to_hash(&digest_b, "checkpoints.digest")
                    && let Ok(parsed) = DocumentCheckpointPayload::decode_verified(
                        &payload_b,
                        digest,
                        self.config.max_checkpoint_bytes,
                    )
                {
                    live_roots.insert(parsed.source_root);
                }
            }
        }
        // e) Explicit live pins.
        {
            let mut s = tx.prepare(
                "SELECT target_kind, target_id FROM pins WHERE expires_at_ms IS NULL OR expires_at_ms > ?1",
            )?;
            for row in s.query_map(params![now_ms as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })? {
                let (kind, id_b) = row?;
                if kind == "root" && id_b.len() == 32 {
                    live_roots.insert(bytes_to_hash(&id_b, "pins.target_id")?);
                }
            }
        }
        // f) Live file observations and derived outputs.
        {
            let mut s =
                tx.prepare("SELECT object_root FROM file_observations WHERE expires_at_ms > ?1")?;
            for row in s.query_map(params![now_ms as i64], |r| r.get::<_, Vec<u8>>(0))? {
                live_roots.insert(bytes_to_hash(&row?, "file_observations.object_root")?);
            }
        }
        {
            let mut s = tx.prepare("SELECT output_object FROM derived")?;
            for row in s.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
                live_roots.insert(bytes_to_hash(&row?, "derived.output_object")?);
            }
        }

        // Also preserve any object directly referenced by a document_version row
        // (until history pruning deletes old document_version rows), so FK integrity holds.
        {
            let mut s = tx.prepare("SELECT DISTINCT source_root FROM document_versions")?;
            for row in s.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
                live_roots.insert(bytes_to_hash(&row?, "document_versions.fk")?);
            }
        }

        // Mark: BFS reachable object graph.
        let mut reachable = BTreeSet::<ObjectId>::new();
        let mut queue = VecDeque::<ObjectId>::new();
        for &root in &live_roots {
            if reachable.insert(root) {
                queue.push_back(root);
            }
        }
        while let Some(id) = queue.pop_front() {
            if let Some(obj) = Self::get_object_from_conn(&tx, id)? {
                match obj.kind {
                    2 if obj.payload.len() == 72 => {
                        let chunk: ObjectId = obj.payload[0..32].try_into().unwrap();
                        if reachable.insert(chunk) {
                            queue.push_back(chunk);
                        }
                    }
                    3 if obj.payload.len() == 104 => {
                        let left: ObjectId = obj.payload[0..32].try_into().unwrap();
                        let right: ObjectId = obj.payload[32..64].try_into().unwrap();
                        if reachable.insert(left) {
                            queue.push_back(left);
                        }
                        if reachable.insert(right) {
                            queue.push_back(right);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Sweep unreachable objects in bounded batch.
        let all_hashes: Vec<Vec<u8>> = {
            let mut s = tx.prepare("SELECT hash FROM objects")?;
            s.query_map([], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut deleted_objects = 0usize;
        {
            let mut del_stmt = tx.prepare("DELETE FROM objects WHERE hash = ?1")?;
            for hash_b in all_hashes {
                if deleted_objects >= batch_limit {
                    break;
                }
                let id = bytes_to_hash(&hash_b, "objects.hash")?;
                if !reachable.contains(&id) {
                    del_stmt.execute(params![id.as_slice()])?;
                    deleted_objects += 1;
                }
            }
        }
        tx.commit()?;

        Ok(GcReport {
            live_roots: live_roots.len(),
            reachable_objects: reachable.len(),
            deleted_objects,
        })
    }
}

fn upsert_projection_intent_in_tx(
    tx: &Transaction<'_>,
    intent: &ProjectionIntentRecord,
) -> StoreResult<()> {
    let mut stmt = tx.prepare(
        r#"INSERT INTO projection_intents (
            document_id, desired_sequence, desired_path, desired_deleted,
            prior_sequence, prior_path, prior_digest, status,
            observed_conflict_id, error_detail
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        ON CONFLICT(document_id) DO UPDATE SET
            desired_sequence = excluded.desired_sequence,
            desired_path = excluded.desired_path,
            desired_deleted = excluded.desired_deleted,
            prior_sequence = excluded.prior_sequence,
            prior_path = excluded.prior_path,
            prior_digest = excluded.prior_digest,
            status = excluded.status,
            observed_conflict_id = excluded.observed_conflict_id,
            error_detail = excluded.error_detail"#,
    )?;
    stmt.execute(params![
        intent.document_id.as_uuid().as_bytes().as_slice(),
        intent.desired_sequence.get() as i64,
        intent.desired_path.as_str(),
        i64::from(intent.desired_deleted),
        intent.prior_sequence.map(|s| s.get() as i64),
        intent.prior_path.as_ref().map(|p| p.as_str()),
        intent.prior_digest.as_ref().map(|d| d.as_slice()),
        intent.status.as_str(),
        intent.observed_conflict_id.map(|u| u.as_bytes().to_vec()),
        intent.error_detail.as_deref(),
    ])?;
    Ok(())
}

/// Consistent online backup using SQLite's Backup API into an exclusively
/// created `0600` file, followed by `sync_all`. Never copies a live WAL file directly.
pub(crate) fn online_backup_connection(src: &Connection, dest_path: &Path) -> StoreResult<()> {
    create_exclusive_db_file(dest_path)?;
    let mut dst = Connection::open_with_flags(
        dest_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    configure_and_verify_connection(&dst)?;
    {
        let backup = Backup::new(src, &mut dst)?;
        backup.run_to_completion(128, Duration::from_millis(5), None)?;
    }
    // Fold any WAL frames into the main backup database file cleanly before closing.
    dst.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    drop(dst);
    File::open(dest_path)?.sync_all()?;
    Ok(())
}

fn pre_migration_backup_path(db_path: &Path, old_version: u32) -> PathBuf {
    let file_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.sqlite");
    let candidate =
        db_path.with_file_name(format!("{file_name}.pre-migration-v{old_version}.sqlite"));
    if !candidate.exists() {
        return candidate;
    }
    db_path.with_file_name(format!(
        "{file_name}.pre-migration-v{old_version}-{}.sqlite",
        Uuid::new_v4().simple()
    ))
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn to_u64(value: i64, field: &str) -> StoreResult<u64> {
    u64::try_from(value)
        .map_err(|_| StoreError::Corrupt(format!("negative integer {value} in {field}")))
}

fn bytes_to_uuid(bytes: &[u8], field: &str) -> StoreResult<Uuid> {
    let arr: [u8; 16] = bytes
        .try_into()
        .map_err(|_| StoreError::Corrupt(format!("invalid 16-byte UUID in {field}")))?;
    Ok(Uuid::from_bytes(arr))
}

fn bytes_to_hash(bytes: &[u8], field: &str) -> StoreResult<[u8; 32]> {
    bytes
        .try_into()
        .map_err(|_| StoreError::Corrupt(format!("invalid 32-byte hash in {field}")))
}

fn dialect_to_str(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::CommonMark => "commonmark-0.31.2",
        Dialect::Gfm => "smd-gfm/0.1",
    }
}

fn dialect_from_str(value: &str) -> StoreResult<Dialect> {
    match value {
        "commonmark-0.31.2" => Ok(Dialect::CommonMark),
        "smd-gfm/0.1" => Ok(Dialect::Gfm),
        _ => Err(StoreError::Corrupt(format!("unknown dialect {value:?}"))),
    }
}

type RawDocVersionRow = (
    i64,
    String,
    String,
    i64,
    String,
    Vec<u8>,
    Option<Vec<u8>>,
    i64,
    i64,
    i64,
);

fn decode_doc_version_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawDocVersionRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn finish_doc_version(
    document_id: DocumentId,
    row: RawDocVersionRow,
) -> StoreResult<DocumentVersionRecord> {
    let (seq_i, path, path_key, del_i, dialect_s, root_b, chk_b, src_r, path_r, ref_r) = row;
    Ok(DocumentVersionRecord {
        document_id,
        sequence: Sequence::new(to_u64(seq_i, "document_versions.sequence")?)?,
        path: RelativePath::new(path)?,
        path_key,
        deleted: del_i != 0,
        dialect: dialect_from_str(&dialect_s)?,
        source_root: bytes_to_hash(&root_b, "document_versions.source_root")?,
        block_checkpoint_id: match chk_b {
            Some(b) => Some(bytes_to_uuid(&b, "document_versions.block_checkpoint_id")?),
            None => None,
        },
        source_revision: Sequence::new(to_u64(src_r, "source_revision")?)?,
        path_revision: Sequence::new(to_u64(path_r, "path_revision")?)?,
        references_revision: Sequence::new(to_u64(ref_r, "references_revision")?)?,
    })
}

type RawIdentityRow = (Vec<u8>, i64, String, i64, Option<i64>, i64, i64, i64);

fn finish_identity_record(object_id: BlockId, row: RawIdentityRow) -> StoreResult<IdentityRecord> {
    let (doc_b, live_i, kind, created_i, deleted_i, src_r, place_r, sec_r) = row;
    Ok(IdentityRecord {
        object_id,
        document_id: DocumentId::from_uuid(bytes_to_uuid(&doc_b, "identity_current.document_id")?)?,
        live: live_i != 0,
        kind,
        created_sequence: Sequence::new(to_u64(created_i, "created_sequence")?)?,
        deleted_sequence: match deleted_i {
            Some(v) => Some(Sequence::new(to_u64(v, "deleted_sequence")?)?),
            None => None,
        },
        source_revision: Sequence::new(to_u64(src_r, "source_revision")?)?,
        placement_revision: Sequence::new(to_u64(place_r, "placement_revision")?)?,
        section_revision: Sequence::new(to_u64(sec_r, "section_revision")?)?,
    })
}
