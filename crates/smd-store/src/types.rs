//! Strongly typed durable records for the SMD SQLite store.

use crate::crypto::{
    DOMAIN_CHECKPOINT, DOMAIN_COMMIT_ENVELOPE, canonical_json_bytes, sha256_domain,
};
use crate::error::{StoreError, StoreResult};
use crate::tickets::TicketKind;
use serde::{Deserialize, Serialize};
use smd_text::SourceBuffer;
use smd_text::objects::{Object, ObjectId};
use smd_types::{
    BlockId, Dialect, DocumentId, Epoch, ProposalId, RelativePath, Sequence, TransactionId,
    WorkspaceId,
};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const COMMIT_ENVELOPE_VERSION: u16 = 1;
pub const CHECKPOINT_FORMAT_VERSION: u16 = 1;
pub const PROPOSAL_FORMAT_VERSION: u16 = 1;

/// Workspace-level metadata (ticket signing secret is intentionally omitted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceHeader {
    pub id: WorkspaceId,
    pub epoch: Epoch,
    pub schema_version: u32,
    pub head_sequence: Sequence,
    pub head_root: ObjectId,
    pub last_issuance_ms: u64,
    pub history_retention_sequence: Sequence,
    pub attempt_retention_ms: u64,
    pub proposal_retention_ms: u64,
    pub clock_regressions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentVersionRecord {
    pub document_id: DocumentId,
    pub sequence: Sequence,
    pub path: RelativePath,
    /// Normalized path key for live-document uniqueness (e.g. exact or case-folded
    /// according to workspace platform policy; never alters stored `path` spelling).
    pub path_key: String,
    pub deleted: bool,
    pub dialect: Dialect,
    pub source_root: ObjectId,
    pub block_checkpoint_id: Option<Uuid>,
    pub source_revision: Sequence,
    pub path_revision: Sequence,
    pub references_revision: Sequence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityRecord {
    pub object_id: BlockId,
    pub document_id: DocumentId,
    pub live: bool,
    pub kind: String,
    pub created_sequence: Sequence,
    pub deleted_sequence: Option<Sequence>,
    pub source_revision: Sequence,
    pub placement_revision: Sequence,
    pub section_revision: Sequence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteSplice {
    pub start: usize,
    pub end: usize,
    pub insert: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityDeltaAction {
    Created,
    Updated,
    Moved,
    Split,
    Merged,
    Tombstoned,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityDelta {
    pub sequence: Sequence,
    pub object_id: BlockId,
    pub document_id: DocumentId,
    pub action: IdentityDeltaAction,
    pub kind: String,
    pub live: bool,
    pub source_revision: Sequence,
    pub placement_revision: Sequence,
    pub section_revision: Sequence,
    #[serde(default)]
    pub predecessors: Vec<BlockId>,
    #[serde(default)]
    pub successors: Vec<BlockId>,
    #[serde(default)]
    pub new_range: Option<ByteRange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentCommitSummary {
    pub document_id: DocumentId,
    pub path: RelativePath,
    pub deleted: bool,
    pub source_root: [u8; 32],
    #[serde(default)]
    pub splices: Vec<ByteSplice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitEnvelope {
    pub format_version: u16,
    pub transaction_id: TransactionId,
    pub sequence: Sequence,
    pub principal: String,
    pub proposal_id: Option<ProposalId>,
    pub prev_workspace_root: [u8; 32],
    pub new_workspace_root: [u8; 32],
    pub touched_documents: Vec<DocumentCommitSummary>,
    #[serde(default)]
    pub generated_ids: Vec<BlockId>,
}

impl CommitEnvelope {
    pub fn encode_and_digest(&self, max_bytes: usize) -> StoreResult<(Vec<u8>, [u8; 32])> {
        if self.format_version != COMMIT_ENVELOPE_VERSION {
            return Err(StoreError::UnsupportedVersion(format!(
                "commit envelope version {}",
                self.format_version
            )));
        }
        let value = serde_json::to_value(self)?;
        let bytes = canonical_json_bytes(&value, max_bytes)?;
        let digest = sha256_domain(DOMAIN_COMMIT_ENVELOPE, &bytes);
        Ok((bytes, digest))
    }

    pub fn decode_verified(
        bytes: &[u8],
        expected_digest: [u8; 32],
        max_bytes: usize,
    ) -> StoreResult<Self> {
        if bytes.len() > max_bytes {
            return Err(StoreError::LimitExceeded(
                "commit envelope exceeds maximum bytes".into(),
            ));
        }
        let actual_digest = sha256_domain(DOMAIN_COMMIT_ENVELOPE, bytes);
        if actual_digest != expected_digest {
            return Err(StoreError::Corrupt(
                "commit envelope digest mismatch".into(),
            ));
        }
        let envelope: Self = serde_json::from_slice(bytes)
            .map_err(|e| StoreError::Corrupt(format!("malformed commit envelope JSON: {e}")))?;
        if envelope.format_version != COMMIT_ENVELOPE_VERSION {
            return Err(StoreError::UnsupportedVersion(format!(
                "commit envelope version {}",
                envelope.format_version
            )));
        }
        Ok(envelope)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRecord {
    pub sequence: Sequence,
    pub transaction_id: TransactionId,
    pub principal: String,
    pub proposal_id: Option<ProposalId>,
    pub prev_workspace_root: ObjectId,
    pub new_workspace_root: ObjectId,
    pub envelope: CommitEnvelope,
    pub envelope_digest: [u8; 32],
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Retained,
    Accepted,
    Conflicted,
    Rejected,
    Abandoned,
}

impl ProposalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retained => "retained",
            Self::Accepted => "accepted",
            Self::Conflicted => "conflicted",
            Self::Rejected => "rejected",
            Self::Abandoned => "abandoned",
        }
    }

    pub fn parse(value: &str) -> StoreResult<Self> {
        match value {
            "retained" => Ok(Self::Retained),
            "accepted" => Ok(Self::Accepted),
            "conflicted" => Ok(Self::Conflicted),
            "rejected" => Ok(Self::Rejected),
            "abandoned" => Ok(Self::Abandoned),
            _ => Err(StoreError::Corrupt(format!(
                "unknown proposal status {value:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub proposal_id: ProposalId,
    pub principal: String,
    pub format_version: u16,
    pub operations_json: Vec<u8>,
    pub frozen_reads_json: Vec<u8>,
    pub base_epoch: Epoch,
    pub base_sequence: Sequence,
    pub digest: [u8; 32],
    pub status: ProposalStatus,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub parent_proposal_id: Option<ProposalId>,
    pub metadata_revision: u64,
}

/// Optional authenticated proposal-creation ticket for idempotent `retain_proposal`.
#[derive(Debug, Clone)]
pub struct ProposalTicketInput {
    pub token: String,
    pub context_id: smd_types::ContextId,
    pub request_digest: [u8; 32],
}

#[derive(Debug, Clone)]
pub struct RetainProposalRequest {
    pub proposal_id: ProposalId,
    pub principal: String,
    pub operations_json: Vec<u8>,
    pub frozen_reads_json: Vec<u8>,
    pub base_epoch: Epoch,
    pub base_sequence: Sequence,
    pub digest: [u8; 32],
    pub status: ProposalStatus,
    pub now_ms: u64,
    pub proposal_ttl_ms: u64,
    pub commit_ticket_ttl_ms: u64,
    pub parent_proposal_id: Option<ProposalId>,
    pub proposal_ticket: Option<ProposalTicketInput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainProposalOutcome {
    pub proposal: ProposalRecord,
    pub commit_ticket: String,
    pub replayed: bool,
    pub clock_regression: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    pub ticket_kind: TicketKind,
    pub ticket_nonce: [u8; 16],
    pub principal: String,
    pub proposal_id: Option<ProposalId>,
    pub request_digest: [u8; 32],
    pub terminal_result: Vec<u8>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionStatus {
    Pending,
    Projected,
    Blocked,
    Error,
}

impl ProjectionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Projected => "projected",
            Self::Blocked => "blocked",
            Self::Error => "error",
        }
    }

    pub fn parse(value: &str) -> StoreResult<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "projected" => Ok(Self::Projected),
            "blocked" => Ok(Self::Blocked),
            "error" => Ok(Self::Error),
            _ => Err(StoreError::Corrupt(format!(
                "unknown projection status {value:?}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionIntentRecord {
    pub document_id: DocumentId,
    pub desired_sequence: Sequence,
    pub desired_path: RelativePath,
    pub desired_deleted: bool,
    pub prior_sequence: Option<Sequence>,
    pub prior_path: Option<RelativePath>,
    pub prior_digest: Option<[u8; 32]>,
    pub status: ProjectionStatus,
    pub observed_conflict_id: Option<Uuid>,
    pub error_detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileObservationRecord {
    pub observation_id: Uuid,
    pub path: RelativePath,
    pub object_root: ObjectId,
    pub observed_digest: [u8; 32],
    pub stat_json: Vec<u8>,
    pub known_base_sequence: Option<Sequence>,
    pub retained_proposal_id: Option<ProposalId>,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointBlockEntry {
    pub block_id: BlockId,
    pub kind: String,
    pub start: usize,
    pub end: usize,
    pub live: bool,
    pub source_revision: Sequence,
    pub placement_revision: Sequence,
    pub section_revision: Sequence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentCheckpointPayload {
    pub format_version: u16,
    pub document_id: DocumentId,
    pub sequence: Sequence,
    pub source_root: [u8; 32],
    pub parser_version: String,
    pub blocks: Vec<CheckpointBlockEntry>,
}

impl DocumentCheckpointPayload {
    pub fn encode_and_digest(&self, max_bytes: usize) -> StoreResult<(Vec<u8>, [u8; 32])> {
        if self.format_version != CHECKPOINT_FORMAT_VERSION {
            return Err(StoreError::UnsupportedVersion(format!(
                "checkpoint format version {}",
                self.format_version
            )));
        }
        let value = serde_json::to_value(self)?;
        let bytes = canonical_json_bytes(&value, max_bytes)?;
        let digest = sha256_domain(DOMAIN_CHECKPOINT, &bytes);
        Ok((bytes, digest))
    }

    pub fn decode_verified(
        bytes: &[u8],
        expected_digest: [u8; 32],
        max_bytes: usize,
    ) -> StoreResult<Self> {
        if bytes.len() > max_bytes {
            return Err(StoreError::LimitExceeded(
                "checkpoint payload exceeds maximum bytes".into(),
            ));
        }
        let actual_digest = sha256_domain(DOMAIN_CHECKPOINT, bytes);
        if actual_digest != expected_digest {
            return Err(StoreError::Corrupt(
                "checkpoint payload digest mismatch".into(),
            ));
        }
        let payload: Self = serde_json::from_slice(bytes)
            .map_err(|e| StoreError::Corrupt(format!("malformed checkpoint JSON: {e}")))?;
        if payload.format_version != CHECKPOINT_FORMAT_VERSION {
            return Err(StoreError::UnsupportedVersion(format!(
                "checkpoint format version {}",
                payload.format_version
            )));
        }
        Ok(payload)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointRecord {
    pub checkpoint_id: Uuid,
    pub workspace_sequence: Sequence,
    pub workspace_root: ObjectId,
    pub document_id: Option<DocumentId>,
    pub format_version: u16,
    pub parser_version: String,
    pub payload: Vec<u8>,
    pub digest: [u8; 32],
    pub complete: bool,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayedBlock {
    pub block_id: BlockId,
    pub kind: String,
    pub range: Option<ByteRange>,
    pub live: bool,
    pub source_revision: Sequence,
    pub placement_revision: Sequence,
    pub section_revision: Sequence,
}

#[derive(Debug)]
pub struct ReplayedDocumentState {
    pub document_id: DocumentId,
    pub sequence: Sequence,
    pub checkpoint_sequence: Sequence,
    pub source_root: ObjectId,
    pub source: SourceBuffer,
    pub blocks: BTreeMap<BlockId, ReplayedBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinTarget {
    Root(ObjectId),
    Checkpoint(Uuid),
    Proposal(ProposalId),
}

impl PinTarget {
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Root(_) => "root",
            Self::Checkpoint(_) => "checkpoint",
            Self::Proposal(_) => "proposal",
        }
    }

    pub fn id_bytes(&self) -> Vec<u8> {
        match self {
            Self::Root(hash) => hash.to_vec(),
            Self::Checkpoint(id) => id.as_bytes().to_vec(),
            Self::Proposal(id) => id.as_uuid().as_bytes().to_vec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinRecord {
    pub pin_id: Uuid,
    pub target: PinTarget,
    pub principal: String,
    pub reason: String,
    pub expires_at_ms: Option<u64>,
    pub quota_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedRecord {
    pub artifact_id: Uuid,
    pub version: u64,
    pub generator: String,
    pub config_digest: [u8; 32],
    pub input_tokens_json: Vec<u8>,
    pub output_object: ObjectId,
    pub freshness_json: Vec<u8>,
    pub created_sequence: Sequence,
    pub dependency_targets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStateRecord {
    pub index_id: String,
    pub covered_sequence: Sequence,
    pub covered_root: ObjectId,
    pub generation: u64,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct CommitTicketInput {
    pub token: String,
    pub request_digest: [u8; 32],
    pub terminal_result: Vec<u8>,
    pub now_ms: u64,
    pub attempt_ttl_ms: u64,
}

#[derive(Debug, Clone)]
pub struct CommitEntry {
    pub transaction_id: TransactionId,
    pub expected_head_sequence: Sequence,
    pub expected_head_root: ObjectId,
    pub new_workspace_root: ObjectId,
    pub principal: String,
    pub proposal_id: Option<ProposalId>,
    pub commit_ticket: Option<CommitTicketInput>,
    pub new_objects: BTreeMap<ObjectId, Object>,
    pub document_versions: Vec<DocumentVersionRecord>,
    pub identity_updates: Vec<IdentityRecord>,
    pub identity_deltas: Vec<IdentityDelta>,
    pub projection_intents: Vec<ProjectionIntentRecord>,
    pub commit_envelope: CommitEnvelope,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitEntryOutcome {
    Committed {
        sequence: Sequence,
        transaction_id: TransactionId,
        new_workspace_root: ObjectId,
    },
    Replayed {
        terminal_result: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalCheckpointReport {
    pub busy: bool,
    pub log_frames: i64,
    pub checkpointed_frames: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupReport {
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub schema_version: u32,
    pub head_sequence: Sequence,
    pub head_root: ObjectId,
    pub sqlite_version: String,
    pub verified_objects: usize,
    pub verified_commits: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RestoreOptions {
    /// Set true when restoring an older snapshot that discards newer acknowledged
    /// state: rotates workspace epoch and ticket signing secret so old contexts
    /// and tickets are invalidated (STORAGE.md §10).
    pub start_new_epoch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntegrityReport {
    pub sqlite_integrity_ok: bool,
    pub foreign_keys_ok: bool,
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub schema_version: u32,
    pub head_sequence: Sequence,
    pub head_root: ObjectId,
    pub objects_checked: usize,
    pub commits_checked: usize,
    pub document_versions_checked: usize,
    pub checkpoints_checked: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcReport {
    pub live_roots: usize,
    pub reachable_objects: usize,
    pub deleted_objects: usize,
}
