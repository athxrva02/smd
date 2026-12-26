use serde_json::json;
use smd_store::crypto::{
    DOMAIN_PROPOSAL_DIGEST, DOMAIN_REQUEST_DIGEST, bounded_canonical_digest, sha256_domain,
};
use smd_store::{
    COMMIT_ENVELOPE_VERSION, CommitEntry, CommitEntryOutcome, CommitEnvelope, CommitTicketInput,
    DocumentVersionRecord, DurableStore, ProposalStatus, ProposalTicketInput,
    RetainProposalRequest, SqliteStore, StoreConfig, StoreError, compute_workspace_root,
};
use smd_text::SourceBuffer;
use smd_types::{
    ContextId, Dialect, DocumentId, ErrorKind, ProposalId, RelativePath, Sequence, TransactionId,
    WorkspaceId,
};
use std::collections::BTreeSet;

#[test]
fn proposal_ticket_replay_mismatch_and_expiry_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 10_000, StoreConfig::default()).unwrap();
    let epoch = store.header().unwrap().epoch;
    let ctx = ContextId::new();

    // Issue a short-lived proposal ticket (expires at 15_000).
    let (ticket, _) = store
        .issue_proposal_ticket("alice", ctx, 10_000, 5_000)
        .unwrap();
    let ops = br#"[{"type":"create_document"}]"#.to_vec();
    let digest_a = sha256_domain(DOMAIN_REQUEST_DIGEST, &ops);
    let digest_b = sha256_domain(DOMAIN_REQUEST_DIGEST, b"different-request");

    let p1 = ProposalId::new();
    let first = store
        .retain_proposal(RetainProposalRequest {
            proposal_id: p1,
            principal: "alice".into(),
            operations_json: ops.clone(),
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: epoch,
            base_sequence: Sequence::ZERO,
            digest: sha256_domain(DOMAIN_PROPOSAL_DIGEST, &ops),
            status: ProposalStatus::Retained,
            now_ms: 11_000,
            proposal_ttl_ms: 100_000,
            commit_ticket_ttl_ms: 100_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: ticket.clone(),
                context_id: ctx,
                request_digest: digest_a,
            }),
        })
        .unwrap();
    assert!(!first.replayed);

    // Retry AFTER ticket expiry (now_ms = 50_000 > 15_000): MUST still replay exact original outcome!
    let replay = store
        .retain_proposal(RetainProposalRequest {
            proposal_id: ProposalId::new(),
            principal: "alice".into(),
            operations_json: ops.clone(),
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: epoch,
            base_sequence: Sequence::ZERO,
            digest: sha256_domain(DOMAIN_PROPOSAL_DIGEST, &ops),
            status: ProposalStatus::Retained,
            now_ms: 50_000,
            proposal_ttl_ms: 100_000,
            commit_ticket_ttl_ms: 100_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: ticket.clone(),
                context_id: ctx,
                request_digest: digest_a,
            }),
        })
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.proposal.proposal_id, p1);
    assert_eq!(replay.commit_ticket, first.commit_ticket);

    // Reuse same ticket with DIFFERENT semantic request digest -> IDEMPOTENCY_MISMATCH.
    let mismatch = store
        .retain_proposal(RetainProposalRequest {
            proposal_id: ProposalId::new(),
            principal: "alice".into(),
            operations_json: ops.clone(),
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: epoch,
            base_sequence: Sequence::ZERO,
            digest: sha256_domain(DOMAIN_PROPOSAL_DIGEST, &ops),
            status: ProposalStatus::Retained,
            now_ms: 12_000,
            proposal_ttl_ms: 100_000,
            commit_ticket_ttl_ms: 100_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: ticket,
                context_id: ctx,
                request_digest: digest_b,
            }),
        })
        .unwrap_err();
    assert!(matches!(mismatch, StoreError::IdempotencyMismatch));
    assert_eq!(mismatch.error_kind(), ErrorKind::IdempotencyMismatch);

    // Unused expired ticket -> IDEMPOTENCY_EXPIRED.
    let (unused_ticket, _) = store
        .issue_proposal_ticket("alice", ctx, 10_000, 1_000)
        .unwrap();
    let expired = store
        .retain_proposal(RetainProposalRequest {
            proposal_id: ProposalId::new(),
            principal: "alice".into(),
            operations_json: ops,
            frozen_reads_json: b"[]".to_vec(),
            base_epoch: epoch,
            base_sequence: Sequence::ZERO,
            digest: digest_a,
            status: ProposalStatus::Retained,
            now_ms: 20_000,
            proposal_ttl_ms: 100_000,
            commit_ticket_ttl_ms: 100_000,
            parent_proposal_id: None,
            proposal_ticket: Some(ProposalTicketInput {
                token: unused_ticket,
                context_id: ctx,
                request_digest: digest_a,
            }),
        })
        .unwrap_err();
    assert!(matches!(expired, StoreError::TicketExpired));
    assert_eq!(expired.error_kind(), ErrorKind::IdempotencyExpired);
}

#[test]
fn commit_ticket_idempotency_across_restart_conflict_replay_and_namespace_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let ws_id = WorkspaceId::new();
    let prop1 = ProposalId::new();
    let prop2 = ProposalId::new();
    let doc_id = DocumentId::new();

    let (commit_ticket1, commit_ticket2, req_digest1, req_digest2, prop_ticket) = {
        let mut store =
            SqliteStore::create(&db_path, ws_id, 1_000, StoreConfig::default()).unwrap();
        let epoch = store.header().unwrap().epoch;
        let (pt, _) = store
            .issue_proposal_ticket("agent-x", ContextId::new(), 1_000, 10_000)
            .unwrap();

        let r1 = store
            .retain_proposal(RetainProposalRequest {
                proposal_id: prop1,
                principal: "agent-x".into(),
                operations_json: b"[]".to_vec(),
                frozen_reads_json: b"[]".to_vec(),
                base_epoch: epoch,
                base_sequence: Sequence::ZERO,
                digest: [1u8; 32],
                status: ProposalStatus::Retained,
                now_ms: 1_100,
                proposal_ttl_ms: 60_000,
                commit_ticket_ttl_ms: 5_000, // expires at 6_100
                parent_proposal_id: None,
                proposal_ticket: None,
            })
            .unwrap();

        let r2 = store
            .retain_proposal(RetainProposalRequest {
                proposal_id: prop2,
                principal: "agent-x".into(),
                operations_json: b"[]".to_vec(),
                frozen_reads_json: b"[]".to_vec(),
                base_epoch: epoch,
                base_sequence: Sequence::ZERO,
                digest: [2u8; 32],
                status: ProposalStatus::Retained,
                now_ms: 1_200,
                proposal_ttl_ms: 60_000,
                commit_ticket_ttl_ms: 60_000,
                parent_proposal_id: None,
                proposal_ticket: None,
            })
            .unwrap();

        let d1 = [0x11u8; 32];
        let d2 = [0x22u8; 32];

        // Commit proposal 1 with its commit ticket.
        let header = store.header().unwrap();
        let buf = SourceBuffer::new("# Hello\n");
        let exp = buf.export_objects(&BTreeSet::new()).unwrap();
        let seq1 = Sequence::new(1).unwrap();
        let dv = DocumentVersionRecord {
            document_id: doc_id,
            sequence: seq1,
            path: RelativePath::new("hello.md").unwrap(),
            path_key: "hello.md".into(),
            deleted: false,
            dialect: Dialect::CommonMark,
            source_root: exp.root,
            block_checkpoint_id: None,
            source_revision: seq1,
            path_revision: seq1,
            references_revision: seq1,
        };
        let root1 = compute_workspace_root(header.head_root, seq1, std::slice::from_ref(&dv));
        let tx_id = TransactionId::new();
        let entry = CommitEntry {
            transaction_id: tx_id,
            expected_head_sequence: Sequence::ZERO,
            expected_head_root: header.head_root,
            new_workspace_root: root1,
            principal: "agent-x".into(),
            proposal_id: Some(prop1),
            commit_ticket: Some(CommitTicketInput {
                token: r1.commit_ticket.clone(),
                request_digest: d1,
                terminal_result: br#"{"status":"accepted","seq":"1"}"#.to_vec(),
                now_ms: 2_000,
                attempt_ttl_ms: 86_400_000,
            }),
            new_objects: exp.objects,
            document_versions: vec![dv],
            identity_updates: vec![],
            identity_deltas: vec![],
            projection_intents: vec![],
            commit_envelope: CommitEnvelope {
                format_version: COMMIT_ENVELOPE_VERSION,
                transaction_id: tx_id,
                sequence: seq1,
                principal: "agent-x".into(),
                proposal_id: Some(prop1),
                prev_workspace_root: header.head_root,
                new_workspace_root: root1,
                touched_documents: vec![],
                generated_ids: vec![],
            },
            timestamp_ms: 2_000,
        };
        let out = store.commit_batch(vec![entry]).unwrap();
        assert!(matches!(out[0], CommitEntryOutcome::Committed { .. }));

        // Record a terminal conflict outcome for proposal 2 (consumes NO content sequence).
        let conflict_payload = br#"{"error":"STALE_READ"}"#.to_vec();
        let (recorded, replayed) = store
            .record_terminal_attempt(
                "agent-x",
                prop2,
                &r2.commit_ticket,
                d2,
                ProposalStatus::Conflicted,
                conflict_payload.clone(),
                2_100,
                86_400_000,
            )
            .unwrap();
        assert!(!replayed);
        assert_eq!(recorded, conflict_payload);
        assert_eq!(store.header().unwrap().head_sequence, seq1);

        (r1.commit_ticket, r2.commit_ticket, d1, d2, pt)
    };

    // Reopen store and test retries!
    let mut store = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
    let header = store.header().unwrap();
    assert_eq!(header.head_sequence.get(), 1);

    // Retry commit 1 AFTER ticket expiry (now_ms = 99_999 > 6_100): replays exact original result!
    let dummy_entry = CommitEntry {
        transaction_id: TransactionId::new(),
        expected_head_sequence: Sequence::ZERO, // Even stale base doesn't matter for replay!
        expected_head_root: [0; 32],
        new_workspace_root: [0; 32],
        principal: "agent-x".into(),
        proposal_id: Some(prop1),
        commit_ticket: Some(CommitTicketInput {
            token: commit_ticket1.clone(),
            request_digest: req_digest1,
            terminal_result: vec![],
            now_ms: 99_999,
            attempt_ttl_ms: 86_400_000,
        }),
        new_objects: Default::default(),
        document_versions: vec![],
        identity_updates: vec![],
        identity_deltas: vec![],
        projection_intents: vec![],
        commit_envelope: CommitEnvelope {
            format_version: COMMIT_ENVELOPE_VERSION,
            transaction_id: TransactionId::new(),
            sequence: Sequence::new(1).unwrap(),
            principal: "agent-x".into(),
            proposal_id: Some(prop1),
            prev_workspace_root: [0; 32],
            new_workspace_root: [0; 32],
            touched_documents: vec![],
            generated_ids: vec![],
        },
        timestamp_ms: 99_999,
    };
    let replayed = store.commit_batch(vec![dummy_entry.clone()]).unwrap();
    assert_eq!(
        replayed,
        vec![CommitEntryOutcome::Replayed {
            terminal_result: br#"{"status":"accepted","seq":"1"}"#.to_vec(),
        }]
    );
    // Sequence MUST NOT advance on replay!
    assert_eq!(store.header().unwrap().head_sequence.get(), 1);

    // Retrying conflicted proposal 2 replays the exact conflict!
    let (conflict_replay, was_replayed) = store
        .record_terminal_attempt(
            "agent-x",
            prop2,
            &commit_ticket2,
            req_digest2,
            ProposalStatus::Conflicted,
            b"ignored".to_vec(),
            99_999,
            86_400_000,
        )
        .unwrap();
    assert!(was_replayed);
    assert_eq!(conflict_replay, br#"{"error":"STALE_READ"}"#);

    // Using a proposal ticket as a commit ticket fails namespace separation!
    let mut wrong_kind = dummy_entry.clone();
    wrong_kind.commit_ticket.as_mut().unwrap().token = prop_ticket;
    assert!(matches!(
        store.commit_batch(vec![wrong_kind]),
        Err(StoreError::InvalidTicket(_))
    ));

    // Reusing commit_ticket1 with a different digest fails IDEMPOTENCY_MISMATCH!
    let mut wrong_digest = dummy_entry;
    wrong_digest.commit_ticket.as_mut().unwrap().request_digest = [0x99; 32];
    assert!(matches!(
        store.commit_batch(vec![wrong_digest]),
        Err(StoreError::IdempotencyMismatch)
    ));

    // Accepted proposal cannot be abandoned (PROTOCOL.md §10).
    let prop1_rec = store.get_proposal(prop1).unwrap().unwrap();
    assert!(matches!(
        store.update_proposal_status(
            prop1,
            prop1_rec.metadata_revision,
            ProposalStatus::Abandoned
        ),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn clock_regression_clamps_issuance_and_persists_regression_count() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    {
        let mut store =
            SqliteStore::create(&db_path, WorkspaceId::new(), 50_000, StoreConfig::default())
                .unwrap();
        let (_t1, reg1) = store
            .issue_proposal_ticket("agent", ContextId::new(), 60_000, 10_000)
            .unwrap();
        assert!(!reg1);
        assert_eq!(store.header().unwrap().last_issuance_ms, 60_000);

        // Wall clock jumps backwards to 20_000!
        let (_t2, reg2) = store
            .issue_commit_ticket("agent", ProposalId::new(), 20_000, 10_000)
            .unwrap();
        assert!(reg2);
        let h = store.header().unwrap();
        assert_eq!(h.last_issuance_ms, 60_000);
        assert_eq!(h.clock_regressions, 1);
    }

    // Reopen and confirm clamped watermark and regression counter persisted.
    let mut reopened = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
    let h = reopened.header().unwrap();
    assert_eq!(h.last_issuance_ms, 60_000);
    assert_eq!(h.clock_regressions, 1);

    // Another regressed call increments again without lowering last_issuance_ms.
    let (_t3, reg3) = reopened
        .issue_proposal_ticket("agent", ContextId::new(), 59_999, 5_000)
        .unwrap();
    assert!(reg3);
    assert_eq!(reopened.header().unwrap().clock_regressions, 2);
}

#[test]
fn bounded_canonical_request_digest_is_key_order_invariant_and_bounded() {
    let a = json!({"z": 1, "a": {"d": true, "b": "hi"}});
    let b = json!({"a": {"b": "hi", "d": true}, "z": 1});
    assert_eq!(
        bounded_canonical_digest(DOMAIN_REQUEST_DIGEST, &a, 1024).unwrap(),
        bounded_canonical_digest(DOMAIN_REQUEST_DIGEST, &b, 1024).unwrap()
    );
    assert!(matches!(
        bounded_canonical_digest(DOMAIN_REQUEST_DIGEST, &a, 8),
        Err(StoreError::LimitExceeded(_))
    ));
}
