use smd_store::crypto::{DOMAIN_PROPOSAL_DIGEST, DOMAIN_REQUEST_DIGEST, sha256_domain};
use smd_store::{
    COMMIT_ENVELOPE_VERSION, CommitEntry, CommitEntryOutcome, CommitEnvelope, CommitTicketInput,
    DerivedRecord, DocumentCommitSummary, DocumentVersionRecord, DurableStore,
    FileObservationRecord, IdentityDelta, IdentityDeltaAction, IdentityRecord, IndexStateRecord,
    PinRecord, PinTarget, ProjectionIntentRecord, ProjectionStatus, ProposalStatus,
    ProposalTicketInput, RetainProposalRequest, SqliteStore, StoreConfig, StoreError,
    compute_workspace_root,
};
use smd_text::SourceBuffer;
use smd_text::objects::{Object, ObjectError};
use smd_types::{
    BlockId, ContextId, Dialect, DocumentId, ProposalId, RelativePath, Sequence, TransactionId,
    WorkspaceId,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[allow(clippy::too_many_arguments)]
fn make_commit_entry(
    store: &SqliteStore,
    known_objects: &mut BTreeSet<[u8; 32]>,
    doc_id: DocumentId,
    path: &str,
    text: &str,
    deleted: bool,
    principal: &str,
    proposal_id: Option<ProposalId>,
    commit_ticket: Option<CommitTicketInput>,
    identities: Vec<IdentityRecord>,
    deltas: Vec<IdentityDelta>,
) -> (CommitEntry, SourceBuffer) {
    let header = store.header().unwrap();
    let next_seq = header.head_sequence.next().unwrap();
    let buffer = SourceBuffer::new(text);
    let export = buffer.export_objects(known_objects).unwrap();
    for &id in export.objects.keys() {
        known_objects.insert(id);
    }
    let rel_path = RelativePath::new(path).unwrap();
    let dv = DocumentVersionRecord {
        document_id: doc_id,
        sequence: next_seq,
        path: rel_path.clone(),
        path_key: path.to_lowercase(),
        deleted,
        dialect: Dialect::CommonMark,
        source_root: export.root,
        block_checkpoint_id: None,
        source_revision: next_seq,
        path_revision: next_seq,
        references_revision: next_seq,
    };
    let new_root = compute_workspace_root(header.head_root, next_seq, std::slice::from_ref(&dv));
    let tx_id = TransactionId::new();
    let envelope = CommitEnvelope {
        format_version: COMMIT_ENVELOPE_VERSION,
        transaction_id: tx_id,
        sequence: next_seq,
        principal: principal.into(),
        proposal_id,
        prev_workspace_root: header.head_root,
        new_workspace_root: new_root,
        touched_documents: vec![DocumentCommitSummary {
            document_id: doc_id,
            path: rel_path.clone(),
            deleted,
            source_root: export.root,
            splices: vec![],
        }],
        generated_ids: identities.iter().map(|i| i.object_id).collect(),
    };
    let intent = ProjectionIntentRecord {
        document_id: doc_id,
        desired_sequence: next_seq,
        desired_path: rel_path,
        desired_deleted: deleted,
        prior_sequence: None,
        prior_path: None,
        prior_digest: None,
        status: ProjectionStatus::Pending,
        observed_conflict_id: None,
        error_detail: None,
    };
    let entry = CommitEntry {
        transaction_id: tx_id,
        expected_head_sequence: header.head_sequence,
        expected_head_root: header.head_root,
        new_workspace_root: new_root,
        principal: principal.into(),
        proposal_id,
        commit_ticket,
        new_objects: export.objects,
        document_versions: vec![dv],
        identity_updates: identities,
        identity_deltas: deltas,
        projection_intents: vec![intent],
        commit_envelope: envelope,
        timestamp_ms: 10_000 + next_seq.get(),
    };
    (entry, buffer)
}

#[test]
fn retained_proposals_and_commits_survive_restart_with_historical_source_buffers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let ws_id = WorkspaceId::new();
    let doc_id = DocumentId::new();
    let blk_id = BlockId::new();
    let prop_id = ProposalId::new();
    let ctx_id = ContextId::new();
    let mut known = BTreeSet::new();

    let (epoch, root_v1, root_v2) = {
        let mut store =
            SqliteStore::create(&db_path, ws_id, 5_000, StoreConfig::default()).unwrap();
        let epoch = store.header().unwrap().epoch;

        // Retain proposal with proposal ticket.
        let (prop_ticket, regressed) = store
            .issue_proposal_ticket("agent-1", ctx_id, 5_100, 60_000)
            .unwrap();
        assert!(!regressed);

        let ops_bytes = br#"[{"type":"create_document","path":"docs/spec.md"}]"#.to_vec();
        let reads_bytes = br#"[]"#.to_vec();
        let prop_digest = sha256_domain(DOMAIN_PROPOSAL_DIGEST, &ops_bytes);
        let req_digest = sha256_domain(DOMAIN_REQUEST_DIGEST, &ops_bytes);
        let retained = store
            .retain_proposal(RetainProposalRequest {
                proposal_id: prop_id,
                principal: "agent-1".into(),
                operations_json: ops_bytes.clone(),
                frozen_reads_json: reads_bytes.clone(),
                base_epoch: epoch,
                base_sequence: Sequence::ZERO,
                digest: prop_digest,
                status: ProposalStatus::Retained,
                now_ms: 5_200,
                proposal_ttl_ms: 600_000,
                commit_ticket_ttl_ms: 600_000,
                parent_proposal_id: None,
                proposal_ticket: Some(ProposalTicketInput {
                    token: prop_ticket,
                    context_id: ctx_id,
                    request_digest: req_digest,
                }),
            })
            .unwrap();
        assert!(!retained.replayed);

        // Commit v1 referencing retained proposal and commit ticket.
        let id_v1 = IdentityRecord {
            object_id: blk_id,
            document_id: doc_id,
            live: true,
            kind: "paragraph".into(),
            created_sequence: Sequence::new(1).unwrap(),
            deleted_sequence: None,
            source_revision: Sequence::new(1).unwrap(),
            placement_revision: Sequence::new(1).unwrap(),
            section_revision: Sequence::new(1).unwrap(),
        };
        let delta_v1 = IdentityDelta {
            sequence: Sequence::new(1).unwrap(),
            object_id: blk_id,
            document_id: doc_id,
            action: IdentityDeltaAction::Created,
            kind: "paragraph".into(),
            live: true,
            source_revision: Sequence::new(1).unwrap(),
            placement_revision: Sequence::new(1).unwrap(),
            section_revision: Sequence::new(1).unwrap(),
            predecessors: vec![],
            successors: vec![],
            new_range: Some(smd_store::ByteRange { start: 0, end: 23 }),
        };
        let (entry1, buf1) = make_commit_entry(
            &store,
            &mut known,
            doc_id,
            "docs/spec.md",
            "# Spec\r\n\r\nFirst café.\r\n",
            false,
            "agent-1",
            Some(prop_id),
            Some(CommitTicketInput {
                token: retained.commit_ticket.clone(),
                request_digest: req_digest,
                terminal_result: br#"{"status":"accepted","sequence":"1"}"#.to_vec(),
                now_ms: 5_300,
                attempt_ttl_ms: 86_400_000,
            }),
            vec![id_v1],
            vec![delta_v1],
        );
        let outcomes1 = store.commit_batch(vec![entry1]).unwrap();
        assert!(matches!(
            outcomes1.as_slice(),
            [CommitEntryOutcome::Committed { sequence, .. }] if sequence.get() == 1
        ));

        // Commit v2 editing the document and tombstoning blk_id.
        let id_v2 = IdentityRecord {
            object_id: blk_id,
            document_id: doc_id,
            live: false,
            kind: "paragraph".into(),
            created_sequence: Sequence::new(1).unwrap(),
            deleted_sequence: Some(Sequence::new(2).unwrap()),
            source_revision: Sequence::new(2).unwrap(),
            placement_revision: Sequence::new(2).unwrap(),
            section_revision: Sequence::new(2).unwrap(),
        };
        let (entry2, buf2) = make_commit_entry(
            &store,
            &mut known,
            doc_id,
            "docs/spec.md",
            "# Spec\r\n\r\nSecond café version!\r\n",
            false,
            "agent-2",
            None,
            None,
            vec![id_v2],
            vec![],
        );
        let outcomes2 = store.commit_batch(vec![entry2]).unwrap();
        assert!(matches!(
            outcomes2.as_slice(),
            [CommitEntryOutcome::Committed { sequence, .. }] if sequence.get() == 2
        ));

        (epoch, buf1.object_root(), buf2.object_root())
    };

    // Reopen fresh store instance and verify everything survived durably.
    let reopened = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
    let header = reopened.header().unwrap();
    assert_eq!(header.id, ws_id);
    assert_eq!(header.epoch, epoch);
    assert_eq!(header.head_sequence.get(), 2);

    let prop = reopened.get_proposal(prop_id).unwrap().unwrap();
    assert_eq!(prop.status, ProposalStatus::Accepted);
    assert_eq!(prop.metadata_revision, 2);

    // Historical v1 and current v2 both load exact UTF-8 + CRLF bytes from objects.
    let dv1 = reopened
        .get_document_at(doc_id, Sequence::new(1).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(dv1.source_root, root_v1);
    assert_eq!(
        reopened
            .load_source_buffer(dv1.source_root)
            .unwrap()
            .to_source(),
        "# Spec\r\n\r\nFirst café.\r\n"
    );

    let dv2 = reopened.get_document_current(doc_id).unwrap().unwrap();
    assert_eq!(dv2.source_root, root_v2);
    assert_eq!(
        reopened
            .load_source_buffer(dv2.source_root)
            .unwrap()
            .to_source(),
        "# Spec\r\n\r\nSecond café version!\r\n"
    );

    let id_rec = reopened.get_identity_current(blk_id).unwrap().unwrap();
    assert!(!id_rec.live);
    assert_eq!(id_rec.deleted_sequence, Some(Sequence::new(2).unwrap()));

    let intent = reopened.get_projection_intent(doc_id).unwrap().unwrap();
    assert_eq!(intent.desired_sequence.get(), 2);
    assert_eq!(intent.status, ProjectionStatus::Pending);

    let report = reopened.verify_integrity().unwrap();
    assert!(report.sqlite_integrity_ok);
    assert!(report.foreign_keys_ok);
    assert_eq!(report.commits_checked, 2);
    assert_eq!(report.document_versions_checked, 2);
}

#[test]
fn objects_must_exist_before_roots_and_hash_mismatch_or_collision_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();

    // 1. Hash mismatch rejected before insertion.
    let obj = Object {
        kind: 1,
        version: 1,
        payload: b"hello".to_vec(),
    };
    let mut bad_map = BTreeMap::new();
    bad_map.insert([0xAB; 32], obj.clone());
    assert!(matches!(
        store.put_objects(&bad_map),
        Err(StoreError::Object(ObjectError::HashMismatch))
    ));

    // 2. Document version referencing missing object root fails FK constraint atomically.
    let doc_id = DocumentId::new();
    let header = store.header().unwrap();
    let seq1 = Sequence::new(1).unwrap();
    let missing_root = [0x42; 32];
    let dv = DocumentVersionRecord {
        document_id: doc_id,
        sequence: seq1,
        path: RelativePath::new("missing.md").unwrap(),
        path_key: "missing.md".into(),
        deleted: false,
        dialect: Dialect::CommonMark,
        source_root: missing_root,
        block_checkpoint_id: None,
        source_revision: seq1,
        path_revision: seq1,
        references_revision: seq1,
    };
    let new_root = compute_workspace_root(header.head_root, seq1, std::slice::from_ref(&dv));
    let tx_id = TransactionId::new();
    let entry = CommitEntry {
        transaction_id: tx_id,
        expected_head_sequence: header.head_sequence,
        expected_head_root: header.head_root,
        new_workspace_root: new_root,
        principal: "agent".into(),
        proposal_id: None,
        commit_ticket: None,
        new_objects: BTreeMap::new(), // Deliberately omitted!
        document_versions: vec![dv],
        identity_updates: vec![],
        identity_deltas: vec![],
        projection_intents: vec![],
        commit_envelope: CommitEnvelope {
            format_version: COMMIT_ENVELOPE_VERSION,
            transaction_id: tx_id,
            sequence: seq1,
            principal: "agent".into(),
            proposal_id: None,
            prev_workspace_root: header.head_root,
            new_workspace_root: new_root,
            touched_documents: vec![],
            generated_ids: vec![],
        },
        timestamp_ms: 2_000,
    };
    assert!(store.commit_batch(vec![entry]).is_err());
    assert_eq!(store.header().unwrap().head_sequence, Sequence::ZERO);
    assert!(store.get_commit(seq1).unwrap().is_none());

    // 3. Collision detection: insert valid object, tamper stored payload under same hash,
    //    then re-insert valid object -> MUST detect ObjectError::Collision instead of overwriting!
    let valid_id = obj.id();
    let mut good_map = BTreeMap::new();
    good_map.insert(valid_id, obj.clone());
    store.put_objects(&good_map).unwrap();

    // Tamper stored payload directly via SQLite to simulate a collision/corrupt row.
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute(
            "UPDATE objects SET payload = ?1, byte_length = 5 WHERE hash = ?2",
            rusqlite::params![b"world".as_slice(), valid_id.as_slice()],
        )
        .unwrap();
    }
    assert!(matches!(
        store.put_objects(&good_map),
        Err(StoreError::Object(ObjectError::Collision))
    ));
}

#[test]
fn atomic_commit_batch_persists_all_or_none_and_enforces_live_path_uniqueness() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();
    let mut known = BTreeSet::new();

    // Build a 2-commit batch touching two documents.
    let doc_a = DocumentId::new();
    let doc_b = DocumentId::new();
    let header0 = store.header().unwrap();

    let buf_a = SourceBuffer::new("# A\n");
    let exp_a = buf_a.export_objects(&known).unwrap();
    known.extend(exp_a.objects.keys().copied());
    let seq1 = Sequence::new(1).unwrap();
    let dv_a = DocumentVersionRecord {
        document_id: doc_a,
        sequence: seq1,
        path: RelativePath::new("docs/a.md").unwrap(),
        path_key: "docs/a.md".into(),
        deleted: false,
        dialect: Dialect::CommonMark,
        source_root: exp_a.root,
        block_checkpoint_id: None,
        source_revision: seq1,
        path_revision: seq1,
        references_revision: seq1,
    };
    let root1 = compute_workspace_root(header0.head_root, seq1, std::slice::from_ref(&dv_a));
    let tx1 = TransactionId::new();
    let entry1 = CommitEntry {
        transaction_id: tx1,
        expected_head_sequence: Sequence::ZERO,
        expected_head_root: header0.head_root,
        new_workspace_root: root1,
        principal: "agent-a".into(),
        proposal_id: None,
        commit_ticket: None,
        new_objects: exp_a.objects,
        document_versions: vec![dv_a],
        identity_updates: vec![],
        identity_deltas: vec![],
        projection_intents: vec![],
        commit_envelope: CommitEnvelope {
            format_version: COMMIT_ENVELOPE_VERSION,
            transaction_id: tx1,
            sequence: seq1,
            principal: "agent-a".into(),
            proposal_id: None,
            prev_workspace_root: header0.head_root,
            new_workspace_root: root1,
            touched_documents: vec![],
            generated_ids: vec![],
        },
        timestamp_ms: 2_000,
    };

    let buf_b = SourceBuffer::new("# B\n");
    let exp_b = buf_b.export_objects(&known).unwrap();
    let seq2 = Sequence::new(2).unwrap();
    // Deliberately collide on live path_key "docs/a.md" to prove entire batch rolls back!
    let dv_b_conflict = DocumentVersionRecord {
        document_id: doc_b,
        sequence: seq2,
        path: RelativePath::new("docs/A.md").unwrap(),
        path_key: "docs/a.md".into(),
        deleted: false,
        dialect: Dialect::CommonMark,
        source_root: exp_b.root,
        block_checkpoint_id: None,
        source_revision: seq2,
        path_revision: seq2,
        references_revision: seq2,
    };
    let root2_bad = compute_workspace_root(root1, seq2, std::slice::from_ref(&dv_b_conflict));
    let tx2_bad = TransactionId::new();
    let entry2_bad = CommitEntry {
        transaction_id: tx2_bad,
        expected_head_sequence: seq1,
        expected_head_root: root1,
        new_workspace_root: root2_bad,
        principal: "agent-b".into(),
        proposal_id: None,
        commit_ticket: None,
        new_objects: exp_b.objects.clone(),
        document_versions: vec![dv_b_conflict],
        identity_updates: vec![],
        identity_deltas: vec![],
        projection_intents: vec![],
        commit_envelope: CommitEnvelope {
            format_version: COMMIT_ENVELOPE_VERSION,
            transaction_id: tx2_bad,
            sequence: seq2,
            principal: "agent-b".into(),
            proposal_id: None,
            prev_workspace_root: root1,
            new_workspace_root: root2_bad,
            touched_documents: vec![],
            generated_ids: vec![],
        },
        timestamp_ms: 2_001,
    };

    assert!(
        store
            .commit_batch(vec![entry1.clone(), entry2_bad])
            .is_err()
    );
    // Entry 1 must also be rolled back completely.
    assert_eq!(store.header().unwrap().head_sequence, Sequence::ZERO);
    assert!(store.list_documents_current(true).unwrap().is_empty());

    // Now fix entry 2's path_key and commit the 2-entry batch atomically.
    let dv_b_ok = DocumentVersionRecord {
        document_id: doc_b,
        sequence: seq2,
        path: RelativePath::new("docs/b.md").unwrap(),
        path_key: "docs/b.md".into(),
        deleted: false,
        dialect: Dialect::CommonMark,
        source_root: exp_b.root,
        block_checkpoint_id: None,
        source_revision: seq2,
        path_revision: seq2,
        references_revision: seq2,
    };
    let root2_ok = compute_workspace_root(root1, seq2, std::slice::from_ref(&dv_b_ok));
    let tx2_ok = TransactionId::new();
    let entry2_ok = CommitEntry {
        transaction_id: tx2_ok,
        expected_head_sequence: seq1,
        expected_head_root: root1,
        new_workspace_root: root2_ok,
        principal: "agent-b".into(),
        proposal_id: None,
        commit_ticket: None,
        new_objects: exp_b.objects,
        document_versions: vec![dv_b_ok],
        identity_updates: vec![],
        identity_deltas: vec![],
        projection_intents: vec![],
        commit_envelope: CommitEnvelope {
            format_version: COMMIT_ENVELOPE_VERSION,
            transaction_id: tx2_ok,
            sequence: seq2,
            principal: "agent-b".into(),
            proposal_id: None,
            prev_workspace_root: root1,
            new_workspace_root: root2_ok,
            touched_documents: vec![],
            generated_ids: vec![],
        },
        timestamp_ms: 2_002,
    };
    let outcomes = store.commit_batch(vec![entry1, entry2_ok]).unwrap();
    assert_eq!(outcomes.len(), 2);
    assert_eq!(store.header().unwrap().head_sequence, seq2);
    assert_eq!(store.list_documents_current(false).unwrap().len(), 2);

    // Delete doc_a, then reuse "docs/a.md" for a new document doc_c.
    let mut known_after = BTreeSet::new();
    let (del_entry, _) = make_commit_entry(
        &store,
        &mut known_after,
        doc_a,
        "docs/a.md",
        "# A\n",
        true,
        "agent-a",
        None,
        None,
        vec![],
        vec![],
    );
    store.commit_batch(vec![del_entry]).unwrap();
    let doc_c = DocumentId::new();
    let (reuse_entry, _) = make_commit_entry(
        &store,
        &mut known_after,
        doc_c,
        "docs/a.md",
        "# New A\n",
        false,
        "agent-c",
        None,
        None,
        vec![],
        vec![],
    );
    store.commit_batch(vec![reuse_entry]).unwrap();
    assert_eq!(store.list_documents_current(false).unwrap().len(), 2);
    assert_eq!(store.list_documents_current(true).unwrap().len(), 3);
    store.verify_integrity().unwrap();
}

#[test]
fn auxiliary_tables_and_wal_checkpoint_work_and_persist() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();

    let obs_buf = SourceBuffer::new("external editor bytes\n");
    let obs_exp = obs_buf.export_objects(&BTreeSet::new()).unwrap();
    store.put_objects(&obs_exp.objects).unwrap();

    let derived_obj = Object {
        kind: 16,
        version: 1,
        payload: br#"{"summary":"ok"}"#.to_vec(),
    };
    let derived_id = derived_obj.id();
    let mut derived_map = BTreeMap::new();
    derived_map.insert(derived_id, derived_obj);
    store.put_objects(&derived_map).unwrap();

    store
        .put_file_observation(&FileObservationRecord {
            observation_id: Uuid::new_v4(),
            path: RelativePath::new("notes.md").unwrap(),
            object_root: obs_exp.root,
            observed_digest: sha256_domain(b"RAW", b"external editor bytes\n"),
            stat_json: br#"{"size":22}"#.to_vec(),
            known_base_sequence: None,
            retained_proposal_id: None,
            expires_at_ms: 99_000,
        })
        .unwrap();

    let pin_id = Uuid::new_v4();
    store
        .add_pin(&PinRecord {
            pin_id,
            target: PinTarget::Root(obs_exp.root),
            principal: "agent-1".into(),
            reason: "audit".into(),
            expires_at_ms: None,
            quota_bytes: 1024,
        })
        .unwrap();

    store
        .put_derived(&DerivedRecord {
            artifact_id: Uuid::new_v4(),
            version: 1,
            generator: "lexical-v1".into(),
            config_digest: [7u8; 32],
            input_tokens_json: br#"["r:1"]"#.to_vec(),
            output_object: derived_id,
            freshness_json: br#"{"fresh":true}"#.to_vec(),
            created_sequence: Sequence::ZERO,
            dependency_targets: vec!["doc_1".into(), "blk_1".into()],
        })
        .unwrap();

    store
        .upsert_index_state(&IndexStateRecord {
            index_id: "lexical".into(),
            covered_sequence: Sequence::ZERO,
            covered_root: store.header().unwrap().head_root,
            generation: 1,
            status: "ready".into(),
        })
        .unwrap();

    let wal = store.wal_checkpoint_passive().unwrap();
    assert!(!wal.busy);
    assert!(store.remove_pin(pin_id).unwrap());
    assert!(!store.remove_pin(pin_id).unwrap());
    store.verify_integrity().unwrap();
}
