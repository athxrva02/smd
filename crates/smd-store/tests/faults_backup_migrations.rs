use smd_store::crypto::{DOMAIN_PROPOSAL_DIGEST, DOMAIN_REQUEST_DIGEST, sha256_domain};
use smd_store::{
    COMMIT_ENVELOPE_VERSION, CURRENT_SCHEMA_VERSION, CommitEntry, CommitEntryOutcome,
    CommitEnvelope, CommitTicketInput, DocumentVersionRecord, DurableStore, Failpoint,
    FaultInjector, FaultMode, IdentityRecord, PinRecord, PinTarget, ProposalStatus,
    ProposalTicketInput, RestoreOptions, RetainProposalRequest, SqliteStore, StoreConfig,
    StoreError, compute_workspace_root,
};
use smd_text::SourceBuffer;
use smd_text::objects::Object;
use smd_types::{
    BlockId, ContextId, Dialect, DocumentId, ErrorKind, ProposalId, RelativePath, Sequence,
    TransactionId, WorkspaceId,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[allow(clippy::too_many_arguments)]
fn commit_doc(
    store: &mut SqliteStore,
    known: &mut BTreeSet<[u8; 32]>,
    doc_id: DocumentId,
    path: &str,
    text: &str,
    proposal_id: Option<ProposalId>,
    ticket: Option<CommitTicketInput>,
    identities: Vec<IdentityRecord>,
) -> smd_store::StoreResult<Vec<CommitEntryOutcome>> {
    let header = store.header()?;
    let next_seq = header.head_sequence.next()?;
    let buf = SourceBuffer::new(text);
    let exp = buf.export_objects(known)?;
    let rel = RelativePath::new(path)?;
    let dv = DocumentVersionRecord {
        document_id: doc_id,
        sequence: next_seq,
        path: rel,
        path_key: path.to_lowercase(),
        deleted: false,
        dialect: Dialect::CommonMark,
        source_root: exp.root,
        block_checkpoint_id: None,
        source_revision: next_seq,
        path_revision: next_seq,
        references_revision: next_seq,
    };
    let new_root = compute_workspace_root(header.head_root, next_seq, std::slice::from_ref(&dv));
    let tx_id = TransactionId::new();
    let exported_keys: Vec<[u8; 32]> = exp.objects.keys().copied().collect();
    let entry = CommitEntry {
        transaction_id: tx_id,
        expected_head_sequence: header.head_sequence,
        expected_head_root: header.head_root,
        new_workspace_root: new_root,
        principal: "agent".into(),
        proposal_id,
        commit_ticket: ticket,
        new_objects: exp.objects,
        document_versions: vec![dv],
        identity_updates: identities,
        identity_deltas: vec![],
        projection_intents: vec![],
        commit_envelope: CommitEnvelope {
            format_version: COMMIT_ENVELOPE_VERSION,
            transaction_id: tx_id,
            sequence: next_seq,
            principal: "agent".into(),
            proposal_id,
            prev_workspace_root: header.head_root,
            new_workspace_root: new_root,
            touched_documents: vec![],
            generated_ids: vec![],
        },
        timestamp_ms: 5_000 + next_seq.get(),
    };
    let res = store.commit_batch(vec![entry])?;
    known.extend(exported_keys);
    Ok(res)
}

#[test]
fn every_pre_commit_failpoint_and_disk_full_rolls_back_all_or_none() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let faults = FaultInjector::new();
    let mut store = SqliteStore::create_with_faults(
        &db_path,
        WorkspaceId::new(),
        1_000,
        StoreConfig::default(),
        faults.clone(),
    )
    .unwrap();
    let epoch = store.header().unwrap().epoch;
    let ctx = ContextId::new();
    let (prop_ticket, _) = store
        .issue_proposal_ticket("agent", ctx, 1_100, 60_000)
        .unwrap();
    let ops = b"[]".to_vec();
    let req_digest = sha256_domain(DOMAIN_REQUEST_DIGEST, &ops);

    // 1. Pre-commit proposal failpoints (both FaultMode::Once and DiskFullOnce).
    for (fp, mode) in [
        (Failpoint::BeforeProposalWrite, FaultMode::Once),
        (Failpoint::AfterProposalWrite, FaultMode::DiskFullOnce),
        (Failpoint::AfterAttemptInsert, FaultMode::Once),
        (Failpoint::BeforeCommit, FaultMode::DiskFullOnce),
    ] {
        faults.arm(fp, mode);
        let pid = ProposalId::new();
        let err = store
            .retain_proposal(RetainProposalRequest {
                proposal_id: pid,
                principal: "agent".into(),
                operations_json: ops.clone(),
                frozen_reads_json: b"[]".to_vec(),
                base_epoch: epoch,
                base_sequence: Sequence::ZERO,
                digest: sha256_domain(DOMAIN_PROPOSAL_DIGEST, &ops),
                status: ProposalStatus::Retained,
                now_ms: 1_200,
                proposal_ttl_ms: 60_000,
                commit_ticket_ttl_ms: 60_000,
                parent_proposal_id: None,
                proposal_ticket: Some(ProposalTicketInput {
                    token: prop_ticket.clone(),
                    context_id: ctx,
                    request_digest: req_digest,
                }),
            })
            .unwrap_err();
        assert_eq!(err.error_kind(), ErrorKind::StoreUnavailable);
        assert!(store.get_proposal(pid).unwrap().is_none());
    }

    // Retry proposal cleanly now that faults are cleared; test AfterCommitBeforeReturn!
    faults.arm(Failpoint::AfterCommitBeforeReturn, FaultMode::Once);
    let pid = ProposalId::new();
    let uncertain = store
        .retain_proposal(RetainProposalRequest {
            proposal_id: pid,
            principal: "agent".into(),
            operations_json: ops.clone(),
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: epoch,
            base_sequence: Sequence::ZERO,
            digest: sha256_domain(DOMAIN_PROPOSAL_DIGEST, &ops),
            status: ProposalStatus::Retained,
            now_ms: 1_300,
            proposal_ttl_ms: 60_000,
            commit_ticket_ttl_ms: 60_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: prop_ticket.clone(),
                context_id: ctx,
                request_digest: req_digest,
            }),
        })
        .unwrap_err();
    assert!(matches!(
        uncertain,
        StoreError::FaultInjected(Failpoint::AfterCommitBeforeReturn)
    ));
    // Retrying same proposal ticket after post-commit crash recovers original proposal & commit ticket!
    let recovered_prop = store
        .retain_proposal(RetainProposalRequest {
            proposal_id: ProposalId::new(),
            principal: "agent".into(),
            operations_json: ops.clone(),
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: epoch,
            base_sequence: Sequence::ZERO,
            digest: sha256_domain(DOMAIN_PROPOSAL_DIGEST, &ops),
            status: ProposalStatus::Retained,
            now_ms: 1_400,
            proposal_ttl_ms: 60_000,
            commit_ticket_ttl_ms: 60_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: prop_ticket,
                context_id: ctx,
                request_digest: req_digest,
            }),
        })
        .unwrap();
    assert!(recovered_prop.replayed);
    assert_eq!(recovered_prop.proposal.proposal_id, pid);

    // 2. Pre-commit failpoints during commit_batch (all must roll back completely).
    let doc_id = DocumentId::new();
    let mut known = BTreeSet::new();
    for (fp, mode) in [
        (Failpoint::BeforeObjectInsert, FaultMode::Once),
        (Failpoint::AfterObjectInsert, FaultMode::DiskFullOnce),
        (Failpoint::AfterVersionInsert, FaultMode::Once),
        (Failpoint::AfterIdentityInsert, FaultMode::DiskFullOnce),
        (Failpoint::AfterAttemptInsert, FaultMode::Once),
        (Failpoint::BeforeCommit, FaultMode::DiskFullOnce),
    ] {
        faults.arm(fp, mode);
        let err = commit_doc(
            &mut store,
            &mut known,
            doc_id,
            "fault.md",
            "content\n",
            Some(pid),
            Some(CommitTicketInput {
                token: recovered_prop.commit_ticket.clone(),
                request_digest: req_digest,
                terminal_result: br#"{"accepted":1}"#.to_vec(),
                now_ms: 2_000,
                attempt_ttl_ms: 60_000,
            }),
            vec![],
        )
        .unwrap_err();
        assert_eq!(err.error_kind(), ErrorKind::StoreUnavailable);
        assert_eq!(store.header().unwrap().head_sequence, Sequence::ZERO);
        assert!(store.get_document_current(doc_id).unwrap().is_none());
        assert_eq!(
            store.get_proposal(pid).unwrap().unwrap().status,
            ProposalStatus::Retained
        );
    }

    // 3. Post-commit crash before returning to caller: reopen and retry with same ticket!
    faults.arm(Failpoint::AfterCommitBeforeReturn, FaultMode::Once);
    let post_err = commit_doc(
        &mut store,
        &mut known,
        doc_id,
        "fault.md",
        "content\n",
        Some(pid),
        Some(CommitTicketInput {
            token: recovered_prop.commit_ticket.clone(),
            request_digest: req_digest,
            terminal_result: br#"{"accepted":1}"#.to_vec(),
            now_ms: 2_100,
            attempt_ttl_ms: 60_000,
        }),
        vec![],
    )
    .unwrap_err();
    assert!(matches!(
        post_err,
        StoreError::FaultInjected(Failpoint::AfterCommitBeforeReturn)
    ));
    drop(store);

    let mut reopened = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
    assert_eq!(reopened.header().unwrap().head_sequence.get(), 1);
    let retry = commit_doc(
        &mut reopened,
        &mut known,
        doc_id,
        "fault.md",
        "content\n",
        Some(pid),
        Some(CommitTicketInput {
            token: recovered_prop.commit_ticket,
            request_digest: req_digest,
            terminal_result: vec![],
            now_ms: 2_200,
            attempt_ttl_ms: 60_000,
        }),
        vec![],
    )
    .unwrap();
    assert_eq!(
        retry,
        vec![CommitEntryOutcome::Replayed {
            terminal_result: br#"{"accepted":1}"#.to_vec(),
        }]
    );
    assert_eq!(reopened.header().unwrap().head_sequence.get(), 1);
    reopened.verify_integrity().unwrap();
}

#[test]
fn online_backup_captures_live_wal_while_raw_file_copy_misses_it_and_restore_handles_epochs() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let ws_id = WorkspaceId::new();
    let doc_id = DocumentId::new();
    let mut known = BTreeSet::new();

    let mut store = SqliteStore::create(&db_path, ws_id, 1_000, StoreConfig::default()).unwrap();
    let orig_epoch = store.header().unwrap().epoch;
    let ctx = ContextId::new();
    let (old_prop_ticket, _) = store
        .issue_proposal_ticket("agent", ctx, 1_100, 60_000)
        .unwrap();

    // Commit sequence 1 (wal_autocheckpoint = 0, so commit lives in -wal!).
    commit_doc(
        &mut store,
        &mut known,
        doc_id,
        "live.md",
        "# Sequence 1\n",
        None,
        None,
        vec![],
    )
    .unwrap();
    let wal_path = dir.path().join("state.sqlite-wal");
    assert!(
        std::fs::metadata(&wal_path).unwrap().len() > 0,
        "expected uncheckpointed WAL frames"
    );

    // Negative test: raw copying the live .sqlite file WITHOUT its -wal misses seq 1!
    let raw_copy = dir.path().join("raw-copy.sqlite");
    std::fs::copy(&db_path, &raw_copy).unwrap();
    let raw_conn = rusqlite::Connection::open(&raw_copy).unwrap();
    let raw_head_seq: Option<i64> = raw_conn
        .query_row(
            "SELECT head_sequence FROM workspace WHERE singleton = 1",
            [],
            |r| r.get(0),
        )
        .ok();
    assert_ne!(
        raw_head_seq,
        Some(1),
        "raw copy of uncheckpointed live WAL DB must not be treated as a consistent backup"
    );

    // Supported online backup API captures the live WAL snapshot consistently!
    let backup_path = dir.path().join("backup-seq1.sqlite");
    let report = store.backup_to(&backup_path).unwrap();
    assert_eq!(report.workspace_id, ws_id);
    assert_eq!(report.epoch, orig_epoch);
    assert_eq!(report.head_sequence.get(), 1);
    assert_eq!(report.verified_commits, 1);
    // Backup refuses to overwrite an existing file.
    assert!(matches!(
        store.backup_to(&backup_path),
        Err(StoreError::Io(_))
    ));

    // Advance active store to sequence 2.
    commit_doc(
        &mut store,
        &mut known,
        doc_id,
        "live.md",
        "# Sequence 2\n",
        None,
        None,
        vec![],
    )
    .unwrap();
    assert_eq!(store.header().unwrap().head_sequence.get(), 2);

    // 1. Restore preserving epoch (same-epoch recovery).
    let restored_same_path = dir.path().join("restored-same.sqlite");
    let mut restored_same = SqliteStore::restore_from_backup(
        &backup_path,
        &restored_same_path,
        RestoreOptions {
            start_new_epoch: false,
        },
        StoreConfig::default(),
    )
    .unwrap();
    assert_eq!(restored_same.header().unwrap().epoch, orig_epoch);
    assert_eq!(restored_same.header().unwrap().head_sequence.get(), 1);
    // Old ticket still authenticates under preserved epoch.
    restored_same
        .retain_proposal(RetainProposalRequest {
            proposal_id: ProposalId::new(),
            principal: "agent".into(),
            operations_json: b"[]".to_vec(),
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: orig_epoch,
            base_sequence: Sequence::new(1).unwrap(),
            digest: [1; 32],
            status: ProposalStatus::Retained,
            now_ms: 2_000,
            proposal_ttl_ms: 60_000,
            commit_ticket_ttl_ms: 60_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: old_prop_ticket.clone(),
                context_id: ctx,
                request_digest: [9; 32],
            }),
        })
        .unwrap();

    // 2. Restore with start_new_epoch = true (rollback discarding seq 2 -> rotates epoch & secret!).
    let restored_new_path = dir.path().join("restored-new-epoch.sqlite");
    let mut restored_new = SqliteStore::restore_from_backup(
        &backup_path,
        &restored_new_path,
        RestoreOptions {
            start_new_epoch: true,
        },
        StoreConfig::default(),
    )
    .unwrap();
    let new_epoch = restored_new.header().unwrap().epoch;
    assert_ne!(new_epoch, orig_epoch);
    assert_eq!(restored_new.header().unwrap().head_sequence.get(), 1);
    let loaded = restored_new
        .load_source_buffer(
            restored_new
                .get_document_current(doc_id)
                .unwrap()
                .unwrap()
                .source_root,
        )
        .unwrap();
    assert_eq!(loaded.to_source(), "# Sequence 1\n");

    // Old ticket MUST be rejected under the rotated epoch/secret!
    let rejected = restored_new
        .retain_proposal(RetainProposalRequest {
            proposal_id: ProposalId::new(),
            principal: "agent".into(),
            operations_json: b"[]".to_vec(),
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: new_epoch,
            base_sequence: Sequence::new(1).unwrap(),
            digest: [1; 32],
            status: ProposalStatus::Retained,
            now_ms: 2_000,
            proposal_ttl_ms: 60_000,
            commit_ticket_ttl_ms: 60_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: old_prop_ticket,
                context_id: ctx,
                request_digest: [9; 32],
            }),
        })
        .unwrap_err();
    assert!(matches!(rejected, StoreError::InvalidTicket(_)));
}

#[test]
fn schema_v1_migration_fixture_backs_up_handles_fault_and_upgrades_to_v2() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("v1.sqlite");
    let ws_id = WorkspaceId::new();

    // Create a genuine V1 schema fixture with a real persisted object.
    let sample_obj = Object {
        kind: 1,
        version: 1,
        payload: b"v1 persisted chunk".to_vec(),
    };
    let sample_id = sample_obj.id();
    {
        let conn =
            SqliteStore::create_v1_fixture(&db_path, ws_id, 1_000, StoreConfig::default()).unwrap();
        conn.execute(
            "INSERT INTO objects (hash, kind, format_version, payload, byte_length) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                sample_id.as_slice(),
                i64::from(sample_obj.kind),
                i64::from(sample_obj.version),
                sample_obj.payload.as_slice(),
                sample_obj.payload.len() as i64,
            ],
        )
        .unwrap();
    }

    // 1. Interrupted migration rolls back atomically.
    let faults = FaultInjector::new();
    faults.arm(Failpoint::DuringMigration, FaultMode::Once);
    let err = SqliteStore::open_with_faults(&db_path, StoreConfig::default(), faults)
        .err()
        .unwrap();
    assert!(matches!(
        err,
        StoreError::FaultInjected(Failpoint::DuringMigration)
    ));
    // Pre-migration backup was created before the upgrade attempt.
    assert!(
        dir.path()
            .join("v1.sqlite.pre-migration-v1.sqlite")
            .exists()
    );

    // 2. Clean open succeeds and upgrades atomically to CURRENT_SCHEMA_VERSION, preserving V1 data.
    let upgraded = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
    let h = upgraded.header().unwrap();
    assert_eq!(h.id, ws_id);
    assert_eq!(h.schema_version, CURRENT_SCHEMA_VERSION);
    assert_eq!(upgraded.get_object(sample_id).unwrap(), Some(sample_obj));
    upgraded.verify_integrity().unwrap();
    drop(upgraded);

    // 3. Checksum tamper detection fails closed.
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute(
            "UPDATE schema_migrations SET checksum = ?1 WHERE version = 1",
            rusqlite::params![[0xFFu8; 32].as_slice()],
        )
        .unwrap();
    }
    assert!(matches!(
        SqliteStore::open(&db_path, StoreConfig::default()),
        Err(StoreError::Migration(_))
    ));

    // 4. Future unsupported schema version fails closed with UnsupportedVersion.
    let future_path = dir.path().join("future.sqlite");
    {
        let _store = SqliteStore::create(
            &future_path,
            WorkspaceId::new(),
            1_000,
            StoreConfig::default(),
        )
        .unwrap();
    }
    {
        let raw = rusqlite::Connection::open(&future_path).unwrap();
        raw.execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at_ms, status) VALUES (99, ?1, 1000, 'applied')",
            rusqlite::params![[0xAAu8; 32].as_slice()],
        )
        .unwrap();
    }
    let future_err = SqliteStore::open(&future_path, StoreConfig::default())
        .err()
        .unwrap();
    assert!(matches!(future_err, StoreError::UnsupportedVersion(_)));
    assert_eq!(future_err.error_kind(), ErrorKind::UnsupportedVersion);
}

#[test]
fn gc_reclaims_unreferenced_objects_while_preserving_live_roots_pins_and_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("gc.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();
    let doc_id = DocumentId::new();
    let tomb_id = BlockId::new();
    let mut known = BTreeSet::new();

    // Commit live doc + tombstoned block identity.
    commit_doc(
        &mut store,
        &mut known,
        doc_id,
        "keep.md",
        "# Keep me\n",
        None,
        None,
        vec![IdentityRecord {
            object_id: tomb_id,
            document_id: doc_id,
            live: false,
            kind: "paragraph".into(),
            created_sequence: Sequence::new(1).unwrap(),
            deleted_sequence: Some(Sequence::new(1).unwrap()),
            source_revision: Sequence::new(1).unwrap(),
            placement_revision: Sequence::new(1).unwrap(),
            section_revision: Sequence::new(1).unwrap(),
        }],
    )
    .unwrap();

    // Insert one pinned orphan object and two unreferenced orphan objects.
    let pinned_obj = Object {
        kind: 1,
        version: 1,
        payload: b"pinned-payload".to_vec(),
    };
    let orphan1 = Object {
        kind: 1,
        version: 1,
        payload: b"orphan-one".to_vec(),
    };
    let orphan2 = Object {
        kind: 1,
        version: 1,
        payload: b"orphan-two".to_vec(),
    };
    let mut extra = BTreeMap::new();
    extra.insert(pinned_obj.id(), pinned_obj.clone());
    extra.insert(orphan1.id(), orphan1.clone());
    extra.insert(orphan2.id(), orphan2.clone());
    store.put_objects(&extra).unwrap();

    store
        .add_pin(&PinRecord {
            pin_id: Uuid::new_v4(),
            target: PinTarget::Root(pinned_obj.id()),
            principal: "agent".into(),
            reason: "hold".into(),
            expires_at_ms: Some(50_000),
            quota_bytes: 100,
        })
        .unwrap();

    // Bounded batch of 1 deletes only 1 orphan first.
    let gc1 = store.collect_garbage(10_000, 1).unwrap();
    assert_eq!(gc1.deleted_objects, 1);
    assert!(store.get_object(pinned_obj.id()).unwrap().is_some());

    // Next pass deletes the second orphan while keeping live doc, pinned object, and tombstones.
    let gc2 = store.collect_garbage(10_000, 100).unwrap();
    assert_eq!(gc2.deleted_objects, 1);
    assert!(store.get_object(orphan1.id()).unwrap().is_none());
    assert!(store.get_object(orphan2.id()).unwrap().is_none());
    assert!(store.get_object(pinned_obj.id()).unwrap().is_some());
    assert!(store.get_identity_current(tomb_id).unwrap().is_some());
    assert_eq!(store.header().unwrap().head_sequence.get(), 1);
    store.verify_integrity().unwrap();
}
