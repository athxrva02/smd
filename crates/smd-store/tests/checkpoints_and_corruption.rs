use smd_store::{
    ByteRange, ByteSplice, CHECKPOINT_FORMAT_VERSION, COMMIT_ENVELOPE_VERSION,
    CheckpointBlockEntry, CommitEntry, CommitEnvelope, DocumentCheckpointPayload,
    DocumentCommitSummary, DocumentVersionRecord, DurableStore, Failpoint, FaultInjector,
    FaultMode, IdentityDelta, IdentityDeltaAction, IdentityRecord, SqliteStore, StoreConfig,
    StoreError, compute_workspace_root,
};
use smd_text::objects::ObjectError;
use smd_text::{SourceBuffer, Splice};
use smd_types::{
    BlockId, Dialect, DocumentId, ErrorKind, RelativePath, Sequence, TransactionId, WorkspaceId,
};
use std::collections::BTreeSet;

#[allow(clippy::too_many_arguments)]
fn apply_commit(
    store: &mut SqliteStore,
    known: &mut BTreeSet<[u8; 32]>,
    doc_id: DocumentId,
    path: &str,
    buffer: &SourceBuffer,
    splices: Vec<ByteSplice>,
    identity_updates: Vec<IdentityRecord>,
    identity_deltas: Vec<IdentityDelta>,
) -> Sequence {
    let header = store.header().unwrap();
    let seq = header.head_sequence.next().unwrap();
    let export = buffer.export_objects(known).unwrap();
    known.extend(export.objects.keys().copied());
    let rel = RelativePath::new(path).unwrap();
    let dv = DocumentVersionRecord {
        document_id: doc_id,
        sequence: seq,
        path: rel.clone(),
        path_key: path.to_lowercase(),
        deleted: false,
        dialect: Dialect::CommonMark,
        source_root: export.root,
        block_checkpoint_id: None,
        source_revision: seq,
        path_revision: seq,
        references_revision: seq,
    };
    let new_root = compute_workspace_root(header.head_root, seq, std::slice::from_ref(&dv));
    let tx_id = TransactionId::new();
    let entry = CommitEntry {
        transaction_id: tx_id,
        expected_head_sequence: header.head_sequence,
        expected_head_root: header.head_root,
        new_workspace_root: new_root,
        principal: "editor".into(),
        proposal_id: None,
        commit_ticket: None,
        new_objects: export.objects,
        document_versions: vec![dv],
        identity_updates,
        identity_deltas,
        projection_intents: vec![],
        commit_envelope: CommitEnvelope {
            format_version: COMMIT_ENVELOPE_VERSION,
            transaction_id: tx_id,
            sequence: seq,
            principal: "editor".into(),
            proposal_id: None,
            prev_workspace_root: header.head_root,
            new_workspace_root: new_root,
            touched_documents: vec![DocumentCommitSummary {
                document_id: doc_id,
                path: rel,
                deleted: false,
                source_root: export.root,
                splices,
            }],
            generated_ids: vec![],
        },
        timestamp_ms: 10_000 + seq.get(),
    };
    store.commit_batch(vec![entry]).unwrap();
    seq
}

#[test]
fn checkpoint_and_splice_delta_replay_tracks_shifts_repairs_and_tombstones() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let doc_id = DocumentId::new();
    let b_head = BlockId::new();
    let b_p1 = BlockId::new();
    let b_p2 = BlockId::new();
    let b_split_a = BlockId::new();
    let b_split_b = BlockId::new();

    let mut known = BTreeSet::new();
    // Initial document:
    // "# Title\r\n" -> 0..9
    // "\r\n"        -> 9..11
    // "Alpha\r\n"   -> 11..18
    // "\r\n"        -> 18..20
    // "Beta café\r\n" -> 20..32 ("café" is 5 UTF-8 bytes)
    let text1 = "# Title\r\n\r\nAlpha\r\n\r\nBeta café\r\n";
    assert_eq!(&text1[0..7], "# Title");
    assert_eq!(&text1[11..16], "Alpha");
    assert_eq!(&text1[20..30], "Beta café");

    {
        let mut store =
            SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default())
                .unwrap();
        let buf1 = SourceBuffer::new(text1);
        let seq1 = apply_commit(
            &mut store,
            &mut known,
            doc_id,
            "guide.md",
            &buf1,
            vec![],
            vec![],
            vec![],
        );

        // Write verified checkpoint at seq 1.
        let chk1 = DocumentCheckpointPayload {
            format_version: CHECKPOINT_FORMAT_VERSION,
            document_id: doc_id,
            sequence: seq1,
            source_root: buf1.object_root(),
            parser_version: "pulldown-cmark-0.13.6".into(),
            blocks: vec![
                CheckpointBlockEntry {
                    block_id: b_head,
                    kind: "heading".into(),
                    start: 0,
                    end: 7,
                    live: true,
                    source_revision: seq1,
                    placement_revision: seq1,
                    section_revision: seq1,
                },
                CheckpointBlockEntry {
                    block_id: b_p1,
                    kind: "paragraph".into(),
                    start: 11,
                    end: 16,
                    live: true,
                    source_revision: seq1,
                    placement_revision: seq1,
                    section_revision: seq1,
                },
                CheckpointBlockEntry {
                    block_id: b_p2,
                    kind: "paragraph".into(),
                    start: 20,
                    end: 30,
                    live: true,
                    source_revision: seq1,
                    placement_revision: seq1,
                    section_revision: seq1,
                },
            ],
        };
        store
            .write_document_checkpoint(&chk1, store.header().unwrap().head_root, 1_500)
            .unwrap();

        // Commit 2: Insert prefix before heading (shifts ALL three blocks right by +12 bytes!).
        let prefix = "<!-- top -->";
        let buf2 = buf1
            .apply(&[Splice {
                range: 0..0,
                insert: prefix.into(),
            }])
            .unwrap();
        apply_commit(
            &mut store,
            &mut known,
            doc_id,
            "guide.md",
            &buf2,
            vec![ByteSplice {
                start: 0,
                end: 0,
                insert: prefix.into(),
            }],
            vec![],
            vec![],
        );

        // Commit 3: Split b_p1 ("Alpha" at 23..28) into two paragraphs "One" and "Two",
        // tombstoning b_p1 and creating b_split_a and b_split_b. Downstream b_p2 shifts automatically!
        let replacement = "One\r\n\r\nTwo";
        let buf3 = buf2
            .apply(&[Splice {
                range: 23..28,
                insert: replacement.into(),
            }])
            .unwrap();
        let seq3 = Sequence::new(3).unwrap();
        apply_commit(
            &mut store,
            &mut known,
            doc_id,
            "guide.md",
            &buf3,
            vec![ByteSplice {
                start: 23,
                end: 28,
                insert: replacement.into(),
            }],
            vec![],
            vec![
                IdentityDelta {
                    sequence: seq3,
                    object_id: b_p1,
                    document_id: doc_id,
                    action: IdentityDeltaAction::Split,
                    kind: "paragraph".into(),
                    live: false,
                    source_revision: seq3,
                    placement_revision: seq3,
                    section_revision: seq3,
                    predecessors: vec![],
                    successors: vec![b_split_a, b_split_b],
                    new_range: None,
                },
                IdentityDelta {
                    sequence: seq3,
                    object_id: b_split_a,
                    document_id: doc_id,
                    action: IdentityDeltaAction::Created,
                    kind: "paragraph".into(),
                    live: true,
                    source_revision: seq3,
                    placement_revision: seq3,
                    section_revision: seq3,
                    predecessors: vec![b_p1],
                    successors: vec![],
                    new_range: Some(ByteRange { start: 23, end: 26 }),
                },
                IdentityDelta {
                    sequence: seq3,
                    object_id: b_split_b,
                    document_id: doc_id,
                    action: IdentityDeltaAction::Created,
                    kind: "paragraph".into(),
                    live: true,
                    source_revision: seq3,
                    placement_revision: seq3,
                    section_revision: seq3,
                    predecessors: vec![b_p1],
                    successors: vec![],
                    new_range: Some(ByteRange { start: 30, end: 33 }),
                },
            ],
        );
    }

    // Reopen and replay from seq 1 checkpoint to seq 3!
    let store = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
    let replayed = store
        .replay_document_identities(doc_id, Sequence::new(3).unwrap(), false)
        .unwrap();
    assert_eq!(replayed.checkpoint_sequence.get(), 1);
    assert_eq!(replayed.sequence.get(), 3);

    let read_block = |id: BlockId| {
        let r = replayed.blocks[&id].range.unwrap();
        replayed.source.read(r.start..r.end).unwrap().into_owned()
    };
    assert_eq!(read_block(b_head), "# Title");
    assert!(!replayed.blocks[&b_p1].live);
    assert_eq!(replayed.blocks[&b_p1].range, None);
    assert_eq!(read_block(b_split_a), "One");
    assert_eq!(read_block(b_split_b), "Two");
    assert_eq!(read_block(b_p2), "Beta café");
}

#[test]
fn corrupt_newer_checkpoint_fails_closed_strictly_and_falls_back_to_older_valid_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let doc_id = DocumentId::new();
    let blk = BlockId::new();
    let mut known = BTreeSet::new();

    let faults = FaultInjector::new();
    let mut store = SqliteStore::create_with_faults(
        &db_path,
        WorkspaceId::new(),
        1_000,
        StoreConfig::default(),
        faults.clone(),
    )
    .unwrap();

    let buf1 = SourceBuffer::new("Hello world\n");
    let seq1 = apply_commit(
        &mut store,
        &mut known,
        doc_id,
        "a.md",
        &buf1,
        vec![],
        vec![],
        vec![],
    );
    let chk1 = DocumentCheckpointPayload {
        format_version: CHECKPOINT_FORMAT_VERSION,
        document_id: doc_id,
        sequence: seq1,
        source_root: buf1.object_root(),
        parser_version: "p1".into(),
        blocks: vec![CheckpointBlockEntry {
            block_id: blk,
            kind: "paragraph".into(),
            start: 0,
            end: 11,
            live: true,
            source_revision: seq1,
            placement_revision: seq1,
            section_revision: seq1,
        }],
    };
    store
        .write_document_checkpoint(&chk1, store.header().unwrap().head_root, 1_100)
        .unwrap();

    // Commit 2: prepend "Say: " (5 bytes).
    let buf2 = buf1
        .apply(&[Splice {
            range: 0..0,
            insert: "Say: ".into(),
        }])
        .unwrap();
    let seq2 = apply_commit(
        &mut store,
        &mut known,
        doc_id,
        "a.md",
        &buf2,
        vec![ByteSplice {
            start: 0,
            end: 0,
            insert: "Say: ".into(),
        }],
        vec![],
        vec![],
    );

    // Interruption before checkpoint completion rolls back cleanly, preserving chk1.
    faults.arm(Failpoint::BeforeCheckpointComplete, FaultMode::Once);
    let chk2 = DocumentCheckpointPayload {
        format_version: CHECKPOINT_FORMAT_VERSION,
        document_id: doc_id,
        sequence: seq2,
        source_root: buf2.object_root(),
        parser_version: "p1".into(),
        blocks: vec![CheckpointBlockEntry {
            block_id: blk,
            kind: "paragraph".into(),
            start: 5,
            end: 16,
            live: true,
            source_revision: seq1,
            placement_revision: seq1,
            section_revision: seq1,
        }],
    };
    assert!(matches!(
        store.write_document_checkpoint(&chk2, store.header().unwrap().head_root, 1_200),
        Err(StoreError::FaultInjected(
            Failpoint::BeforeCheckpointComplete
        ))
    ));
    let (latest_before, _) = store.load_latest_checkpoint(doc_id, seq2).unwrap().unwrap();
    assert_eq!(latest_before.workspace_sequence, seq1);

    // Now write valid chk2, then corrupt chk2's payload in SQLite!
    let rec2 = store
        .write_document_checkpoint(&chk2, store.header().unwrap().head_root, 1_300)
        .unwrap();
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute(
            "UPDATE checkpoints SET payload = X'DEADBEEF' WHERE checkpoint_id = ?1",
            rusqlite::params![rec2.checkpoint_id.as_bytes().as_slice()],
        )
        .unwrap();
    }

    // Strict replay and integrity check MUST fail closed!
    let err = store
        .replay_document_identities(doc_id, seq2, false)
        .unwrap_err();
    assert!(matches!(err, StoreError::Corrupt(_)));
    assert_eq!(err.error_kind(), ErrorKind::RecoveryRequired);
    assert!(matches!(
        store.verify_integrity(),
        Err(StoreError::Corrupt(_))
    ));

    // Explicit fallback replay recovers cleanly from valid older checkpoint seq 1!
    let recovered = store
        .replay_document_identities(doc_id, seq2, true)
        .unwrap();
    assert_eq!(recovered.checkpoint_sequence, seq1);
    let r = recovered.blocks[&blk].range.unwrap();
    assert_eq!(
        recovered.source.read(r.start..r.end).unwrap(),
        "Hello world"
    );
}

#[test]
fn corrupt_source_object_and_commit_envelope_detected_on_load_and_open() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let doc_id = DocumentId::new();
    let mut known = BTreeSet::new();

    let (source_root, chunk_hash) = {
        let mut store =
            SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default())
                .unwrap();
        let buf = SourceBuffer::new("Immutable content\n");
        let exp = buf.export_objects(&BTreeSet::new()).unwrap();
        let chunk_hash = *exp.objects.iter().find(|(_, obj)| obj.kind == 1).unwrap().0;
        apply_commit(
            &mut store,
            &mut known,
            doc_id,
            "doc.md",
            &buf,
            vec![],
            vec![],
            vec![],
        );
        (buf.object_root(), chunk_hash)
    };

    // Corrupt a chunk payload byte directly in SQLite (keeping length identical).
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute(
            "UPDATE objects SET payload = ?1 WHERE hash = ?2",
            rusqlite::params![b"Xmmutable content\n".as_slice(), chunk_hash.as_slice()],
        )
        .unwrap();
    }

    let store = SqliteStore::open(&db_path, StoreConfig::default()).unwrap();
    let load_err = store.load_source_buffer(source_root).unwrap_err();
    assert!(matches!(
        load_err,
        StoreError::Object(ObjectError::HashMismatch)
    ));
    assert_eq!(load_err.error_kind(), ErrorKind::RecoveryRequired);
    assert!(matches!(
        store.verify_integrity(),
        Err(StoreError::Object(ObjectError::HashMismatch))
    ));

    // Also corrupt head commit envelope: startup open() itself must fail closed!
    drop(store);
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.execute(
            "UPDATE commits SET commit_envelope = X'7B7D' WHERE sequence = 1",
            [],
        )
        .unwrap();
    }
    let open_err = SqliteStore::open(&db_path, StoreConfig::default())
        .err()
        .unwrap();
    assert!(matches!(open_err, StoreError::Corrupt(_)));
}
