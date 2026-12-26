use proptest::prelude::*;
use smd_store::crypto::TicketSecret;
use smd_store::tickets::{TicketKind, authenticate_ticket};
use smd_store::{
    ByteSplice, CHECKPOINT_FORMAT_VERSION, COMMIT_ENVELOPE_VERSION, CheckpointBlockEntry,
    CommitEntry, CommitEnvelope, DocumentCheckpointPayload, DocumentCommitSummary,
    DocumentVersionRecord, DurableStore, SqliteStore, StoreConfig, compute_workspace_root,
};
use smd_text::{SourceBuffer, Splice};
use smd_types::{
    BlockId, Dialect, DocumentId, Epoch, ProposalId, RelativePath, Sequence, TransactionId,
    WorkspaceId,
};
use std::collections::BTreeSet;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn arbitrary_ticket_strings_never_panic_or_authenticate(token in ".*") {
        let secret = TicketSecret::generate();
        let ws = WorkspaceId::new();
        let epoch = Epoch::new();
        let prop = ProposalId::new();
        let res = authenticate_ticket(
            &token,
            &secret,
            TicketKind::Commit,
            ws,
            epoch,
            "agent",
            *prop.as_uuid().as_bytes(),
        );
        prop_assert!(res.is_err());
    }

    #[test]
    fn random_prefix_and_gap_inserts_replay_exact_block_slices_across_restart(
        inserts in prop::collection::vec("[a-zA-Z0-9 é—]{1,16}", 1..8)
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("prop.sqlite");
        let doc_id = DocumentId::new();
        let b1 = BlockId::new();
        let b2 = BlockId::new();
        let mut known = BTreeSet::new();

        let initial = "BLOCK_ONE\n\nBLOCK_TWO\n";
        let mut flat = initial.to_string();
        let mut buf = SourceBuffer::new(initial);
        let mut b1_start = 0usize;
        let b1_len = "BLOCK_ONE".len();
        let mut b2_start = "BLOCK_ONE\n\n".len();
        let b2_len = "BLOCK_TWO".len();

        let final_seq = {
            let mut store =
                SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default())
                    .unwrap();
            let header0 = store.header().unwrap();
            let seq1 = Sequence::new(1).unwrap();
            let exp1 = buf.export_objects(&known).unwrap();
            known.extend(exp1.objects.keys().copied());
            let rel = RelativePath::new("prop.md").unwrap();
            let dv1 = DocumentVersionRecord {
                document_id: doc_id,
                sequence: seq1,
                path: rel.clone(),
                path_key: "prop.md".into(),
                deleted: false,
                dialect: Dialect::CommonMark,
                source_root: exp1.root,
                block_checkpoint_id: None,
                source_revision: seq1,
                path_revision: seq1,
                references_revision: seq1,
            };
            let root1 = compute_workspace_root(header0.head_root, seq1, std::slice::from_ref(&dv1));
            let tx1 = TransactionId::new();
            store
                .commit_batch(vec![CommitEntry {
                    transaction_id: tx1,
                    expected_head_sequence: Sequence::ZERO,
                    expected_head_root: header0.head_root,
                    new_workspace_root: root1,
                    principal: "prop".into(),
                    proposal_id: None,
                    commit_ticket: None,
                    new_objects: exp1.objects,
                    document_versions: vec![dv1],
                    identity_updates: vec![],
                    identity_deltas: vec![],
                    projection_intents: vec![],
                    commit_envelope: CommitEnvelope {
                        format_version: COMMIT_ENVELOPE_VERSION,
                        transaction_id: tx1,
                        sequence: seq1,
                        principal: "prop".into(),
                        proposal_id: None,
                        prev_workspace_root: header0.head_root,
                        new_workspace_root: root1,
                        touched_documents: vec![DocumentCommitSummary {
                            document_id: doc_id,
                            path: rel.clone(),
                            deleted: false,
                            source_root: exp1.root,
                            splices: vec![],
                        }],
                        generated_ids: vec![],
                    },
                    timestamp_ms: 1_100,
                }])
                .unwrap();

            // Write checkpoint at seq 1.
            let chk = DocumentCheckpointPayload {
                format_version: CHECKPOINT_FORMAT_VERSION,
                document_id: doc_id,
                sequence: seq1,
                source_root: exp1.root,
                parser_version: "prop".into(),
                blocks: vec![
                    CheckpointBlockEntry {
                        block_id: b1,
                        kind: "paragraph".into(),
                        start: b1_start,
                        end: b1_start + b1_len,
                        live: true,
                        source_revision: seq1,
                        placement_revision: seq1,
                        section_revision: seq1,
                    },
                    CheckpointBlockEntry {
                        block_id: b2,
                        kind: "paragraph".into(),
                        start: b2_start,
                        end: b2_start + b2_len,
                        live: true,
                        source_revision: seq1,
                        placement_revision: seq1,
                        section_revision: seq1,
                    },
                ],
            };
            store.write_document_checkpoint(&chk, root1, 1_200).unwrap();

            // Apply random insertions either at byte 0 (before b1) or between b1 and b2.
            for (idx, ins) in inserts.iter().enumerate() {
                let pos = if idx % 2 == 0 {
                    0
                } else {
                    b1_start + b1_len + 1
                };
                flat.insert_str(pos, ins);
                buf = buf
                    .apply(&[Splice {
                        range: pos..pos,
                        insert: ins.clone(),
                    }])
                    .unwrap();
                if pos <= b1_start {
                    b1_start += ins.len();
                    b2_start += ins.len();
                } else if pos <= b2_start {
                    b2_start += ins.len();
                }

                let header = store.header().unwrap();
                let seq = header.head_sequence.next().unwrap();
                let exp = buf.export_objects(&known).unwrap();
                known.extend(exp.objects.keys().copied());
                let dv = DocumentVersionRecord {
                    document_id: doc_id,
                    sequence: seq,
                    path: rel.clone(),
                    path_key: "prop.md".into(),
                    deleted: false,
                    dialect: Dialect::CommonMark,
                    source_root: exp.root,
                    block_checkpoint_id: None,
                    source_revision: seq,
                    path_revision: seq,
                    references_revision: seq,
                };
                let new_root = compute_workspace_root(header.head_root, seq, std::slice::from_ref(&dv));
                let tx_id = TransactionId::new();
                store
                    .commit_batch(vec![CommitEntry {
                        transaction_id: tx_id,
                        expected_head_sequence: header.head_sequence,
                        expected_head_root: header.head_root,
                        new_workspace_root: new_root,
                        principal: "prop".into(),
                        proposal_id: None,
                        commit_ticket: None,
                        new_objects: exp.objects,
                        document_versions: vec![dv],
                        identity_updates: vec![],
                        identity_deltas: vec![],
                        projection_intents: vec![],
                        commit_envelope: CommitEnvelope {
                            format_version: COMMIT_ENVELOPE_VERSION,
                            transaction_id: tx_id,
                            sequence: seq,
                            principal: "prop".into(),
                            proposal_id: None,
                            prev_workspace_root: header.head_root,
                            new_workspace_root: new_root,
                            touched_documents: vec![DocumentCommitSummary {
                                document_id: doc_id,
                                path: rel.clone(),
                                deleted: false,
                                source_root: exp.root,
                                splices: vec![ByteSplice {
                                    start: pos,
                                    end: pos,
                                    insert: ins.clone(),
                                }],
                            }],
                            generated_ids: vec![],
                        },
                        timestamp_ms: 2_000 + seq.get(),
                    }])
                    .unwrap();
            }
            store.header().unwrap().head_sequence
        };

        let reopened = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
        let replayed = reopened
            .replay_document_identities(doc_id, final_seq, false)
            .unwrap();
        prop_assert_eq!(replayed.source.to_source(), flat);
        let r1 = replayed.blocks[&b1].range.unwrap();
        let r2 = replayed.blocks[&b2].range.unwrap();
        prop_assert_eq!(r1.start, b1_start);
        prop_assert_eq!(r1.end, b1_start + b1_len);
        prop_assert_eq!(r2.start, b2_start);
        prop_assert_eq!(r2.end, b2_start + b2_len);
        prop_assert_eq!(replayed.source.read(r1.start..r1.end).unwrap(), "BLOCK_ONE");
        prop_assert_eq!(replayed.source.read(r2.start..r2.end).unwrap(), "BLOCK_TWO");
        reopened.verify_integrity().unwrap();
    }
}
