//! Versioned, checksummed SQLite schema and migration runner (STORAGE.md §§3, 10).

use crate::crypto::{DOMAIN_MIGRATION, sha256_domain};
use crate::error::{StoreError, StoreResult};
use crate::fault::{Failpoint, FaultInjector};
use rusqlite::{Connection, OptionalExtension, params};

pub const CURRENT_SCHEMA_VERSION: u32 = 2;

pub(crate) struct MigrationStep {
    pub version: u32,
    pub sql: &'static str,
}

pub(crate) const MIGRATIONS: &[MigrationStep] = &[
    MigrationStep {
        version: 1,
        sql: r#"
CREATE TABLE workspace (
    id BLOB PRIMARY KEY CHECK (length(id) = 16),
    singleton INTEGER NOT NULL UNIQUE CHECK (singleton = 1),
    epoch BLOB NOT NULL CHECK (length(epoch) = 16),
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1),
    head_sequence INTEGER NOT NULL CHECK (head_sequence >= 0),
    head_root BLOB NOT NULL CHECK (length(head_root) = 32),
    ticket_signing_secret BLOB NOT NULL CHECK (length(ticket_signing_secret) = 32),
    last_issuance_ms INTEGER NOT NULL CHECK (last_issuance_ms >= 0),
    history_retention_sequence INTEGER NOT NULL CHECK (history_retention_sequence >= 0),
    attempt_retention_ms INTEGER NOT NULL CHECK (attempt_retention_ms >= 0),
    proposal_retention_ms INTEGER NOT NULL CHECK (proposal_retention_ms >= 0),
    clock_regressions INTEGER NOT NULL DEFAULT 0 CHECK (clock_regressions >= 0)
) STRICT;

CREATE TABLE objects (
    hash BLOB PRIMARY KEY CHECK (length(hash) = 32),
    kind INTEGER NOT NULL CHECK (kind >= 0 AND kind <= 255),
    format_version INTEGER NOT NULL CHECK (format_version >= 1),
    payload BLOB NOT NULL,
    byte_length INTEGER NOT NULL CHECK (byte_length = length(payload))
) STRICT;

CREATE TABLE commits (
    sequence INTEGER PRIMARY KEY CHECK (sequence >= 1),
    transaction_id BLOB NOT NULL UNIQUE CHECK (length(transaction_id) = 16),
    principal TEXT NOT NULL,
    proposal_id BLOB CHECK (proposal_id IS NULL OR length(proposal_id) = 16),
    prev_workspace_root BLOB NOT NULL CHECK (length(prev_workspace_root) = 32),
    new_workspace_root BLOB NOT NULL CHECK (length(new_workspace_root) = 32),
    commit_envelope BLOB NOT NULL,
    envelope_digest BLOB NOT NULL CHECK (length(envelope_digest) = 32),
    timestamp_ms INTEGER NOT NULL CHECK (timestamp_ms >= 0)
) STRICT;
CREATE INDEX idx_commits_timestamp ON commits(timestamp_ms);

CREATE TABLE document_versions (
    document_id BLOB NOT NULL CHECK (length(document_id) = 16),
    sequence INTEGER NOT NULL CHECK (sequence >= 1),
    path TEXT NOT NULL,
    path_key TEXT NOT NULL,
    deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
    dialect TEXT NOT NULL,
    source_root BLOB NOT NULL CHECK (length(source_root) = 32) REFERENCES objects(hash),
    block_checkpoint_id BLOB CHECK (block_checkpoint_id IS NULL OR length(block_checkpoint_id) = 16),
    source_revision INTEGER NOT NULL CHECK (source_revision >= 0),
    path_revision INTEGER NOT NULL CHECK (path_revision >= 0),
    references_revision INTEGER NOT NULL CHECK (references_revision >= 0),
    PRIMARY KEY (document_id, sequence)
) STRICT;
CREATE INDEX idx_document_versions_doc_desc ON document_versions(document_id, sequence DESC);
CREATE INDEX idx_document_versions_path_history ON document_versions(path_key, sequence DESC);

CREATE TABLE documents_current (
    document_id BLOB PRIMARY KEY CHECK (length(document_id) = 16),
    latest_sequence INTEGER NOT NULL CHECK (latest_sequence >= 1),
    path TEXT NOT NULL,
    path_key TEXT NOT NULL,
    deleted INTEGER NOT NULL CHECK (deleted IN (0, 1)),
    dialect TEXT NOT NULL,
    source_root BLOB NOT NULL CHECK (length(source_root) = 32) REFERENCES objects(hash),
    block_checkpoint_id BLOB CHECK (block_checkpoint_id IS NULL OR length(block_checkpoint_id) = 16),
    source_revision INTEGER NOT NULL CHECK (source_revision >= 0),
    path_revision INTEGER NOT NULL CHECK (path_revision >= 0),
    references_revision INTEGER NOT NULL CHECK (references_revision >= 0),
    FOREIGN KEY (document_id, latest_sequence) REFERENCES document_versions(document_id, sequence)
) STRICT;
CREATE UNIQUE INDEX idx_documents_current_live_path_key
    ON documents_current(path_key) WHERE deleted = 0;

CREATE TABLE identity_current (
    object_id BLOB PRIMARY KEY CHECK (length(object_id) = 16),
    document_id BLOB NOT NULL CHECK (length(document_id) = 16),
    live INTEGER NOT NULL CHECK (live IN (0, 1)),
    kind TEXT NOT NULL,
    created_sequence INTEGER NOT NULL CHECK (created_sequence >= 1),
    deleted_sequence INTEGER CHECK (deleted_sequence IS NULL OR deleted_sequence >= created_sequence),
    source_revision INTEGER NOT NULL CHECK (source_revision >= 0),
    placement_revision INTEGER NOT NULL CHECK (placement_revision >= 0),
    section_revision INTEGER NOT NULL CHECK (section_revision >= 0)
) STRICT;
CREATE INDEX idx_identity_current_doc ON identity_current(document_id, live);

CREATE TABLE identity_deltas (
    sequence INTEGER NOT NULL CHECK (sequence >= 1),
    object_id BLOB NOT NULL CHECK (length(object_id) = 16),
    document_id BLOB NOT NULL CHECK (length(document_id) = 16),
    delta_json BLOB NOT NULL,
    PRIMARY KEY (sequence, object_id)
) STRICT;
CREATE INDEX idx_identity_deltas_object_seq ON identity_deltas(object_id, sequence);
CREATE INDEX idx_identity_deltas_doc_seq ON identity_deltas(document_id, sequence);

CREATE TABLE proposals (
    proposal_id BLOB PRIMARY KEY CHECK (length(proposal_id) = 16),
    principal TEXT NOT NULL,
    format_version INTEGER NOT NULL CHECK (format_version >= 1),
    operations_json BLOB NOT NULL,
    frozen_reads_json BLOB NOT NULL,
    base_epoch BLOB NOT NULL CHECK (length(base_epoch) = 16),
    base_sequence INTEGER NOT NULL CHECK (base_sequence >= 0),
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    status TEXT NOT NULL CHECK (status IN ('retained', 'accepted', 'conflicted', 'rejected', 'abandoned')),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms >= 0),
    parent_proposal_id BLOB CHECK (parent_proposal_id IS NULL OR length(parent_proposal_id) = 16),
    metadata_revision INTEGER NOT NULL DEFAULT 1 CHECK (metadata_revision >= 1)
) STRICT;
CREATE INDEX idx_proposals_principal_status_expiry
    ON proposals(principal, status, expires_at_ms);

CREATE TABLE attempts (
    ticket_kind INTEGER NOT NULL CHECK (ticket_kind IN (1, 2)),
    ticket_nonce BLOB NOT NULL CHECK (length(ticket_nonce) = 16),
    principal TEXT NOT NULL,
    proposal_id BLOB CHECK (proposal_id IS NULL OR length(proposal_id) = 16),
    request_digest BLOB NOT NULL CHECK (length(request_digest) = 32),
    terminal_result BLOB NOT NULL,
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0),
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms >= 0),
    PRIMARY KEY (ticket_kind, ticket_nonce),
    UNIQUE (principal, ticket_kind, ticket_nonce)
) STRICT;
CREATE INDEX idx_attempts_expiry ON attempts(expires_at_ms);
"#,
    },
    MigrationStep {
        version: 2,
        sql: r#"
CREATE TABLE projection_intents (
    document_id BLOB PRIMARY KEY CHECK (length(document_id) = 16),
    desired_sequence INTEGER NOT NULL CHECK (desired_sequence >= 0),
    desired_path TEXT NOT NULL,
    desired_deleted INTEGER NOT NULL CHECK (desired_deleted IN (0, 1)),
    prior_sequence INTEGER CHECK (prior_sequence IS NULL OR prior_sequence >= 0),
    prior_path TEXT,
    prior_digest BLOB CHECK (prior_digest IS NULL OR length(prior_digest) = 32),
    status TEXT NOT NULL CHECK (status IN ('pending', 'projected', 'blocked', 'error')),
    observed_conflict_id BLOB CHECK (observed_conflict_id IS NULL OR length(observed_conflict_id) = 16),
    error_detail TEXT
) STRICT;

CREATE TABLE file_observations (
    observation_id BLOB PRIMARY KEY CHECK (length(observation_id) = 16),
    path TEXT NOT NULL,
    object_root BLOB NOT NULL CHECK (length(object_root) = 32) REFERENCES objects(hash),
    observed_digest BLOB NOT NULL CHECK (length(observed_digest) = 32),
    stat_json BLOB NOT NULL,
    known_base_sequence INTEGER CHECK (known_base_sequence IS NULL OR known_base_sequence >= 0),
    retained_proposal_id BLOB CHECK (retained_proposal_id IS NULL OR length(retained_proposal_id) = 16),
    expires_at_ms INTEGER NOT NULL CHECK (expires_at_ms >= 0)
) STRICT;

CREATE TABLE checkpoints (
    checkpoint_id BLOB PRIMARY KEY CHECK (length(checkpoint_id) = 16),
    workspace_sequence INTEGER NOT NULL CHECK (workspace_sequence >= 0),
    workspace_root BLOB NOT NULL CHECK (length(workspace_root) = 32),
    document_id BLOB CHECK (document_id IS NULL OR length(document_id) = 16),
    format_version INTEGER NOT NULL CHECK (format_version >= 1),
    parser_version TEXT NOT NULL,
    payload BLOB NOT NULL,
    digest BLOB NOT NULL CHECK (length(digest) = 32),
    complete INTEGER NOT NULL CHECK (complete IN (0, 1)),
    created_at_ms INTEGER NOT NULL CHECK (created_at_ms >= 0)
) STRICT;
CREATE INDEX idx_checkpoints_doc_seq
    ON checkpoints(document_id, workspace_sequence DESC, complete);
CREATE INDEX idx_checkpoints_ws_seq
    ON checkpoints(workspace_sequence DESC, complete);

CREATE TABLE pins (
    pin_id BLOB PRIMARY KEY CHECK (length(pin_id) = 16),
    target_kind TEXT NOT NULL CHECK (target_kind IN ('root', 'checkpoint', 'proposal')),
    target_id BLOB NOT NULL,
    principal TEXT NOT NULL,
    reason TEXT NOT NULL,
    expires_at_ms INTEGER CHECK (expires_at_ms IS NULL OR expires_at_ms >= 0),
    quota_bytes INTEGER NOT NULL DEFAULT 0 CHECK (quota_bytes >= 0)
) STRICT;
CREATE INDEX idx_pins_expiry ON pins(expires_at_ms);

CREATE TABLE derived (
    artifact_id BLOB NOT NULL CHECK (length(artifact_id) = 16),
    version INTEGER NOT NULL CHECK (version >= 1),
    generator TEXT NOT NULL,
    config_digest BLOB NOT NULL CHECK (length(config_digest) = 32),
    input_tokens_json BLOB NOT NULL,
    output_object BLOB NOT NULL CHECK (length(output_object) = 32) REFERENCES objects(hash),
    freshness_json BLOB NOT NULL,
    created_sequence INTEGER NOT NULL CHECK (created_sequence >= 0),
    PRIMARY KEY (artifact_id, version)
) STRICT;

CREATE TABLE derived_dependencies (
    artifact_id BLOB NOT NULL CHECK (length(artifact_id) = 16),
    version INTEGER NOT NULL CHECK (version >= 1),
    target_id TEXT NOT NULL,
    PRIMARY KEY (artifact_id, version, target_id),
    FOREIGN KEY (artifact_id, version) REFERENCES derived(artifact_id, version) ON DELETE CASCADE
) STRICT;
CREATE INDEX idx_derived_dependencies_target ON derived_dependencies(target_id);

CREATE TABLE index_state (
    index_id TEXT PRIMARY KEY,
    covered_sequence INTEGER NOT NULL CHECK (covered_sequence >= 0),
    covered_root BLOB NOT NULL CHECK (length(covered_root) = 32),
    generation INTEGER NOT NULL CHECK (generation >= 0),
    status TEXT NOT NULL
) STRICT;
"#,
    },
];

pub(crate) fn migration_checksum(step: &MigrationStep) -> [u8; 32] {
    let mut input = Vec::with_capacity(4 + step.sql.len());
    input.extend_from_slice(&step.version.to_le_bytes());
    input.extend_from_slice(step.sql.as_bytes());
    sha256_domain(DOMAIN_MIGRATION, &input)
}

fn ensure_migrations_table(conn: &Connection) -> StoreResult<()> {
    conn.execute_batch(
        r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY CHECK (version >= 1),
    checksum BLOB NOT NULL CHECK (length(checksum) = 32),
    applied_at_ms INTEGER NOT NULL CHECK (applied_at_ms >= 0),
    status TEXT NOT NULL CHECK (status IN ('applying', 'applied'))
) STRICT;
"#,
    )?;
    Ok(())
}

/// Inspect current schema version and verify all recorded migration checksums
/// and completion states. Rejects future versions and interrupted migrations.
pub(crate) fn verify_existing_migrations(conn: &Connection) -> StoreResult<u32> {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
            [],
            |row| row.get(0),
        )?;
    if !has_table {
        return Ok(0);
    }

    let mut stmt = conn
        .prepare("SELECT version, checksum, status FROM schema_migrations ORDER BY version ASC")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;

    let mut max_version = 0u32;
    for row in rows {
        let (ver_i64, checksum, status) = row?;
        let version = u32::try_from(ver_i64)
            .map_err(|_| StoreError::Migration(format!("invalid migration version {ver_i64}")))?;
        if version > CURRENT_SCHEMA_VERSION {
            return Err(StoreError::UnsupportedVersion(format!(
                "database schema version {version} is newer than supported {CURRENT_SCHEMA_VERSION}"
            )));
        }
        if status != "applied" {
            return Err(StoreError::Migration(format!(
                "migration v{version} is incomplete (status={status:?}); restore from backup"
            )));
        }
        let step = MIGRATIONS
            .iter()
            .find(|m| m.version == version)
            .ok_or_else(|| {
                StoreError::Migration(format!("unknown applied migration version {version}"))
            })?;
        let expected = migration_checksum(step);
        if checksum.as_slice() != expected.as_slice() {
            return Err(StoreError::Migration(format!(
                "checksum mismatch for applied migration v{version}"
            )));
        }
        max_version = max_version.max(version);
    }

    // If workspace table exists, verify workspace.schema_version matches max_version.
    if max_version >= 1 {
        let ws_ver: Option<i64> = conn
            .query_row("SELECT schema_version FROM workspace LIMIT 1", [], |r| {
                r.get(0)
            })
            .optional()?;
        if let Some(ws_ver) = ws_ver {
            let ws_ver_u32 = u32::try_from(ws_ver).map_err(|_| {
                StoreError::Migration(format!("invalid workspace.schema_version {ws_ver}"))
            })?;
            if ws_ver_u32 > CURRENT_SCHEMA_VERSION {
                return Err(StoreError::UnsupportedVersion(format!(
                    "workspace schema version {ws_ver_u32} is newer than supported {CURRENT_SCHEMA_VERSION}"
                )));
            }
            if ws_ver_u32 != max_version {
                return Err(StoreError::Migration(format!(
                    "workspace.schema_version ({ws_ver_u32}) disagrees with schema_migrations ({max_version})"
                )));
            }
        }
    }

    Ok(max_version)
}

/// Apply numbered, checksummed migrations up to `target_version` atomically.
pub(crate) fn apply_migrations_up_to(
    conn: &mut Connection,
    target_version: u32,
    now_ms: u64,
    faults: &FaultInjector,
) -> StoreResult<u32> {
    if target_version > CURRENT_SCHEMA_VERSION {
        return Err(StoreError::UnsupportedVersion(format!(
            "requested target schema version {target_version} exceeds {CURRENT_SCHEMA_VERSION}"
        )));
    }
    ensure_migrations_table(conn)?;
    let mut current = verify_existing_migrations(conn)?;
    if current > target_version {
        return Err(StoreError::Migration(format!(
            "cannot downgrade schema from v{current} to v{target_version}"
        )));
    }

    for step in MIGRATIONS {
        if step.version <= current || step.version > target_version {
            continue;
        }
        let checksum = migration_checksum(step);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at_ms, status) VALUES (?1, ?2, ?3, 'applying')",
            params![i64::from(step.version), checksum.as_slice(), now_ms as i64],
        )?;
        faults.trigger(Failpoint::DuringMigration)?;
        tx.execute_batch(step.sql)?;
        tx.execute(
            "UPDATE schema_migrations SET status = 'applied' WHERE version = ?1",
            params![i64::from(step.version)],
        )?;
        // Keep workspace.schema_version synchronized when upgrading an existing workspace.
        let has_ws: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'workspace')",
            [],
            |r| r.get(0),
        )?;
        if has_ws {
            tx.execute(
                "UPDATE workspace SET schema_version = ?1",
                params![i64::from(step.version)],
            )?;
        }
        tx.commit()?;
        current = step.version;
    }

    Ok(current)
}
