use smd_core::{
    ContextManager, DependencyKind, ScopeHandle, ScopeSelector, SnapshotCatalog, WorkspaceSnapshot,
};
use smd_markdown::{BlockKind, ParsedDocument};
use smd_store::{
    CHECKPOINT_FORMAT_VERSION, COMMIT_ENVELOPE_VERSION, CheckpointBlockEntry, CommitEntry,
    CommitEnvelope, DocumentCheckpointPayload, DocumentCommitSummary, DocumentVersionRecord,
    DurableStore, IdentityRecord, SqliteStore, StoreConfig, compute_workspace_root,
};
use smd_text::SourceBuffer;
use smd_types::{
    BlockId, ContextId, Dialect, DocumentId, Epoch, ErrorKind, Limits, RelativePath, Revision,
    Sequence, Snapshot, TransactionId, WorkspaceId,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use uuid::Uuid;

fn block_kind_str(kind: BlockKind) -> &'static str {
    match kind {
        BlockKind::Document => "document",
        BlockKind::Paragraph => "paragraph",
        BlockKind::Heading => "heading",
        BlockKind::CodeBlock => "code_block",
        BlockKind::List => "list",
        BlockKind::ListItem => "list_item",
        BlockKind::Quote => "quote",
        BlockKind::HtmlBlock => "html_block",
        BlockKind::ThematicBreak => "thematic_break",
        BlockKind::ReferenceDefinition => "reference_definition",
        BlockKind::Opaque => "opaque",
        BlockKind::Trivia => "trivia",
    }
}

/// Commit a document to `SqliteStore` with matching block identities and an optional checkpoint.
fn seed_document(
    store: &mut SqliteStore,
    known: &mut BTreeSet<[u8; 32]>,
    doc_id: DocumentId,
    path: &str,
    markdown: &str,
    write_checkpoint: bool,
) -> (Sequence, Vec<BlockId>) {
    let header = store.header().unwrap();
    let seq = header.head_sequence.next().unwrap();
    let buf = SourceBuffer::new(markdown);
    let parsed = ParsedDocument::parse(markdown).unwrap();
    let export = buf.export_objects(known).unwrap();
    known.extend(export.objects.keys().copied());

    let mut block_ids = Vec::with_capacity(parsed.blocks().len());
    let mut id_records = Vec::with_capacity(parsed.blocks().len());
    let mut chk_blocks = Vec::with_capacity(parsed.blocks().len());
    for pb in parsed.blocks() {
        let bid = BlockId::new();
        block_ids.push(bid);
        let kind = block_kind_str(pb.kind).to_string();
        id_records.push(IdentityRecord {
            object_id: bid,
            document_id: doc_id,
            live: true,
            kind: kind.clone(),
            created_sequence: seq,
            deleted_sequence: None,
            source_revision: seq,
            placement_revision: seq,
            section_revision: seq,
        });
        chk_blocks.push(CheckpointBlockEntry {
            block_id: bid,
            kind,
            start: pb.range.start,
            end: pb.range.end,
            live: true,
            source_revision: seq,
            placement_revision: seq,
            section_revision: seq,
        });
    }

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
    store
        .commit_batch(vec![CommitEntry {
            transaction_id: tx_id,
            expected_head_sequence: header.head_sequence,
            expected_head_root: header.head_root,
            new_workspace_root: new_root,
            principal: "seed".into(),
            proposal_id: None,
            commit_ticket: None,
            new_objects: export.objects,
            document_versions: vec![dv],
            identity_updates: id_records,
            identity_deltas: vec![],
            projection_intents: vec![],
            commit_envelope: CommitEnvelope {
                format_version: COMMIT_ENVELOPE_VERSION,
                transaction_id: tx_id,
                sequence: seq,
                principal: "seed".into(),
                proposal_id: None,
                prev_workspace_root: header.head_root,
                new_workspace_root: new_root,
                touched_documents: vec![DocumentCommitSummary {
                    document_id: doc_id,
                    path: rel,
                    deleted: false,
                    source_root: export.root,
                    splices: vec![],
                }],
                generated_ids: block_ids.clone(),
            },
            timestamp_ms: 1_000 + seq.get(),
        }])
        .unwrap();

    if write_checkpoint {
        store
            .write_document_checkpoint(
                &DocumentCheckpointPayload {
                    format_version: CHECKPOINT_FORMAT_VERSION,
                    document_id: doc_id,
                    sequence: seq,
                    source_root: buf.object_root(),
                    parser_version: "pulldown-cmark-0.13.6".into(),
                    blocks: chk_blocks,
                },
                new_root,
                2_000 + seq.get(),
            )
            .unwrap();
    }

    (seq, block_ids)
}

#[test]
fn bootstrap_loads_documents_lazily_and_warm_reads_skip_cold_loads() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();
    let mut known = BTreeSet::new();

    let doc1 = DocumentId::new();
    let doc2 = DocumentId::new();
    let (_s1, ids1) = seed_document(
        &mut store,
        &mut known,
        doc1,
        "docs/alpha.md",
        "# Alpha\n\nFirst paragraph.\n",
        true,
    );
    let (_s2, _ids2) = seed_document(
        &mut store,
        &mut known,
        doc2,
        "docs/beta.md",
        "# Beta\n\nSecond paragraph.\n",
        false,
    );

    let catalog = SnapshotCatalog::bootstrap_from_store(&store).unwrap();
    let stats0 = catalog.stats();
    assert_eq!(stats0.resident_documents, 0, "bootstrap must be lazy");
    assert_eq!(stats0.cold_loads, 0);
    assert_eq!(stats0.warm_hits, 0);

    let snap = catalog.latest();
    assert_eq!(snap.resolve_path_key("docs/alpha.md"), Some(doc1));
    assert_eq!(snap.resolve_path_key("docs/beta.md"), Some(doc2));

    // First read of doc1 is a cold load; second read is a lock-free warm hit!
    let loaded1 = catalog.load_document(&store, &snap, doc1).unwrap();
    assert_eq!(catalog.stats().cold_loads, 1);
    assert_eq!(catalog.stats().warm_hits, 0);
    assert_eq!(catalog.stats().resident_documents, 1);

    let loaded1_again = catalog.load_document(&store, &snap, doc1).unwrap();
    assert!(Arc::ptr_eq(&loaded1, &loaded1_again));
    assert_eq!(catalog.stats().cold_loads, 1);
    assert_eq!(catalog.stats().warm_hits, 1);

    // Verify exact block read from the loaded document.
    let paragraph_id = ids1
        .iter()
        .copied()
        .find(|id| {
            loaded1
                .blocks
                .get(id)
                .is_some_and(|m| m.kind == BlockKind::Paragraph)
        })
        .unwrap();
    let (_meta, _range, text) = loaded1.read_block_source(paragraph_id).unwrap();
    assert_eq!(text, "First paragraph.");

    // Evicting resident doc forces a fresh cold load on next access without changing snapshot identity.
    snap.document_entry(doc1).unwrap().evict_loaded();
    assert_eq!(catalog.stats().resident_documents, 0);
    let reloaded = catalog.load_document(&store, &snap, doc1).unwrap();
    assert_eq!(reloaded.source.to_source(), "# Alpha\n\nFirst paragraph.\n");
    assert_eq!(catalog.stats().cold_loads, 2);
}

#[test]
fn historical_snapshot_resolves_immutable_durable_versions_and_enforces_retention_floor() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();
    let mut known = BTreeSet::new();

    let doc1 = DocumentId::new();
    let (seq1, _ids1) = seed_document(&mut store, &mut known, doc1, "notes.md", "# V1\n", true);

    // Commit v2 replacing notes.md (new checkpoint at seq 2).
    let (seq2, _ids2) = seed_document(&mut store, &mut known, doc1, "notes.md", "# V2\n", true);

    // Bootstrap only has head (seq 2) in cache; seq 1 must be reconstructed from document_versions!
    let catalog = SnapshotCatalog::bootstrap_from_store(&store).unwrap();
    let head = catalog.latest();
    assert_eq!(head.sequence, seq2);
    assert_eq!(
        catalog
            .load_document(&store, &head, doc1)
            .unwrap()
            .source
            .to_source(),
        "# V2\n"
    );

    let snap1 = catalog
        .snapshot_at(
            &store,
            Snapshot {
                epoch: head.epoch,
                sequence: seq1,
            },
        )
        .unwrap();
    assert_eq!(snap1.sequence, seq1);
    assert_eq!(
        catalog
            .load_document(&store, &snap1, doc1)
            .unwrap()
            .source
            .to_source(),
        "# V1\n"
    );

    // Wrong epoch or sequence below retention floor fails with SnapshotExpired.
    let wrong_epoch = catalog
        .snapshot_at(
            &store,
            Snapshot {
                epoch: Epoch::new(),
                sequence: seq1,
            },
        )
        .unwrap_err();
    assert_eq!(wrong_epoch.kind, ErrorKind::SnapshotExpired);

    catalog.set_retention_floor(seq2);
    let expired = catalog
        .snapshot_at(
            &store,
            Snapshot {
                epoch: head.epoch,
                sequence: seq1,
            },
        )
        .unwrap_err();
    assert_eq!(expired.kind, ErrorKind::SnapshotExpired);
}

#[test]
fn context_leases_quotas_busy_serialization_and_expiry_pin_safety() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();
    let catalog = SnapshotCatalog::bootstrap_from_store(&store).unwrap();
    let snap = catalog.latest();

    let limits = Limits {
        contexts_per_workspace: 3,
        contexts_per_principal: 2,
        dependencies_per_context: 2,
        context_lease_ms: 10_000,
        context_lifetime_ms: 25_000,
        ..Limits::default()
    };
    let manager = ContextManager::new(limits).unwrap();

    // Open 2 contexts for alice (hits per-principal cap of 2).
    let c1 = ContextId::new();
    let c2 = ContextId::new();
    let c3 = ContextId::new();
    let lease1 = manager
        .open_context(c1, "alice", Arc::clone(&snap), Some(5_000), 1_000)
        .unwrap();
    assert_eq!(lease1.expires_at_ms, 6_000);
    assert_eq!(lease1.max_expires_at_ms, 26_000);

    manager
        .open_context(c2, "alice", Arc::clone(&snap), None, 1_000)
        .unwrap();
    let err = manager
        .open_context(c3, "alice", Arc::clone(&snap), None, 1_000)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::ResourceExhausted);

    // Bob can still open up to workspace cap (3 total), then 4th fails.
    let b1 = ContextId::new();
    manager
        .open_context(b1, "bob", Arc::clone(&snap), None, 1_000)
        .unwrap();
    let ws_full = manager
        .open_context(ContextId::new(), "carol", Arc::clone(&snap), None, 1_000)
        .unwrap_err();
    assert_eq!(ws_full.kind, ErrorKind::ResourceExhausted);

    // Per-context concurrency guard: second operation on c1 returns CONTEXT_BUSY while first is in flight.
    let guard = manager.begin_operation(c1, "alice", 2_000).unwrap();
    let busy = manager.begin_operation(c1, "alice", 2_000).err().unwrap();
    assert_eq!(busy.kind, ErrorKind::ContextBusy);
    // Separate context c2 still runs concurrently without blocking!
    let guard2 = manager.begin_operation(c2, "alice", 2_000).unwrap();
    // Concurrent expiry eviction while c1 is in flight MUST NOT drop the pinned snapshot underneath it!
    let evicted = manager.evict_expired(7_000);
    assert_eq!(evicted, 0);
    assert_eq!(guard.snapshot().sequence, Sequence::ZERO);
    drop(guard);
    drop(guard2);

    // Now that c1 is idle and past its 6_000 expiry, renew fails ContextExpired.
    let expired = manager
        .renew_context(c1, "alice", 5_000, 7_000)
        .unwrap_err();
    assert_eq!(expired.kind, ErrorKind::ContextExpired);

    // Renewing c2 caps at max_expires_at_ms (26_000).
    let renewed1 = manager.renew_context(c2, "alice", 10_000, 10_000).unwrap();
    assert_eq!(renewed1.expires_at_ms, 20_000);
    let renewed2 = manager.renew_context(c2, "alice", 10_000, 19_000).unwrap();
    assert_eq!(renewed2.expires_at_ms, 26_000);

    // Wrong principal is Unauthorized.
    let unauth = manager.renew_context(c2, "bob", 1_000, 20_000).unwrap_err();
    assert_eq!(unauth.kind, ErrorKind::Unauthorized);

    // Closing is idempotent even for unknown IDs.
    assert!(manager.close_context(c2));
    assert!(manager.close_context(c2));
    assert!(manager.close_context(ContextId::new()));
}

#[test]
fn tracked_reads_scopes_omissions_quota_and_deterministic_freeze() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let mut store =
        SqliteStore::create(&db_path, WorkspaceId::new(), 1_000, StoreConfig::default()).unwrap();
    let mut known = BTreeSet::new();

    let doc_id = DocumentId::new();
    let (_seq, ids) = seed_document(
        &mut store,
        &mut known,
        doc_id,
        "docs/runbook.md",
        "# Top\n\nIntro paragraph.\n\n## Details\n\nBody paragraph.\n\n### Deep\n\nDeep text.\n",
        true,
    );
    let catalog = SnapshotCatalog::bootstrap_from_store(&store).unwrap();
    let snap = catalog.latest();
    let loaded = catalog.load_document(&store, &snap, doc_id).unwrap();

    let heading_top = loaded.section_order[0];
    let intro_para = ids
        .iter()
        .copied()
        .find(|id| {
            loaded
                .read_block_source(*id)
                .is_ok_and(|(_, _, t)| t.starts_with("Intro"))
        })
        .unwrap();

    let manager = ContextManager::new(Limits::default()).unwrap();
    let ctx = ContextId::new();
    manager
        .open_context(ctx, "agent-1", Arc::clone(&snap), None, 2_000)
        .unwrap();

    // 1. Outline read with max_depth=2 omits the level-3 heading and reports omitted=true + scope handle.
    let outline = manager
        .read_outline(&catalog, &store, ctx, "agent-1", doc_id, 2, 100, 2_100)
        .unwrap();
    assert_eq!(outline.total_sections, 3);
    assert_eq!(outline.items.len(), 2);
    assert!(outline.omitted);
    assert_eq!(outline.read_set_generation, 1);
    assert!(outline.scope.handle.as_str().starts_with("scope_"));
    // ScopeHandle roundtrips through str parsing.
    assert_eq!(
        outline
            .scope
            .handle
            .to_string()
            .parse::<ScopeHandle>()
            .unwrap(),
        outline.scope.handle
    );

    // 2. Raw block read omits document.references; semantic block read includes it.
    let raw_block = manager
        .read_block(
            &catalog, &store, ctx, "agent-1", doc_id, intro_para, true, 2_200,
        )
        .unwrap();
    assert_eq!(raw_block.markdown, "Intro paragraph.");
    let frozen_raw = manager.freeze_read_set(ctx, "agent-1", 2_250).unwrap();
    assert_eq!(frozen_raw.generation, 2);
    assert!(
        frozen_raw
            .get(DependencyKind::BlockSource, &intro_para.to_string())
            .is_some()
    );
    assert!(
        frozen_raw
            .get(DependencyKind::BlockPlacement, &intro_para.to_string())
            .is_some()
    );
    assert!(
        frozen_raw
            .get(DependencyKind::DocumentReferences, &doc_id.to_string())
            .is_none()
    );

    // 3. Semantic section read + scope observation + catalog + derived artifact.
    let section = manager
        .read_section(&catalog, &store, ctx, "agent-1", doc_id, heading_top, 2_300)
        .unwrap();
    assert!(section.markdown.starts_with("# Top"));
    let (ws_scope, _) = manager
        .observe_scope(
            &catalog,
            &store,
            ctx,
            "agent-1",
            ScopeSelector::Workspace,
            2_400,
        )
        .unwrap();
    let (_cat_rev, _) = manager.observe_catalog(ctx, "agent-1", 2_500).unwrap();
    let art_id = Uuid::new_v4();
    let art_rev = Revision::new(snap.epoch.as_uuid(), 1).unwrap();
    manager
        .observe_derived_artifact(ctx, "agent-1", art_id, art_rev, 2_600)
        .unwrap();

    // Earlier frozen read set MUST remain completely unchanged by later reads!
    assert_eq!(frozen_raw.generation, 2);
    assert!(
        frozen_raw
            .get(
                DependencyKind::WorkspaceCatalog,
                &snap.workspace_id.to_string()
            )
            .is_none()
    );

    let frozen_full = manager.freeze_read_set(ctx, "agent-1", 2_700).unwrap();
    assert!(frozen_full.generation > frozen_raw.generation);
    assert!(
        frozen_full
            .get(DependencyKind::DocumentReferences, &doc_id.to_string())
            .is_some()
    );
    assert!(
        frozen_full
            .get(DependencyKind::SectionContent, &heading_top.to_string())
            .is_some()
    );
    assert!(
        frozen_full
            .get(DependencyKind::ScopeContent, ws_scope.handle.as_str())
            .is_some()
    );
    assert!(
        frozen_full
            .get(
                DependencyKind::WorkspaceCatalog,
                &snap.workspace_id.to_string()
            )
            .is_some()
    );
    assert!(
        frozen_full
            .get(
                DependencyKind::DerivedArtifact,
                &format!("art_{}", art_id.hyphenated())
            )
            .is_some()
    );

    // 4. Dependency quota overflow fails BEFORE mutating read set or returning an untracked read!
    let tiny_limits = Limits {
        dependencies_per_context: 1,
        ..Limits::default()
    };
    let tiny_mgr = ContextManager::new(tiny_limits).unwrap();
    let tiny_ctx = ContextId::new();
    tiny_mgr
        .open_context(tiny_ctx, "agent-1", Arc::clone(&snap), None, 3_000)
        .unwrap();
    // read_block needs >= 2 dependencies (block.source + block.placement), so it MUST fail ResourceExhausted.
    let overflow = tiny_mgr
        .read_block(
            &catalog, &store, tiny_ctx, "agent-1", doc_id, intro_para, true, 3_100,
        )
        .unwrap_err();
    assert_eq!(overflow.kind, ErrorKind::ResourceExhausted);
    assert!(
        tiny_mgr
            .freeze_read_set(tiny_ctx, "agent-1", 3_200)
            .unwrap()
            .is_empty()
    );

    // 5. Publishing a newer snapshot updates catalog.latest() atomically without disturbing pinned contexts.
    let newer = Arc::new(WorkspaceSnapshot {
        workspace_id: snap.workspace_id,
        epoch: snap.epoch,
        sequence: snap.sequence.next().unwrap(),
        head_root: [0xEE; 32],
        catalog_revision: snap.catalog_revision.next().unwrap(),
        workspace_content_revision: snap.workspace_content_revision.next().unwrap(),
        documents: snap.documents.clone(),
        paths: snap.paths.clone(),
        tombstones: snap.tombstones.clone(),
    });
    catalog.publish(Arc::clone(&newer));
    assert_eq!(catalog.latest().sequence, newer.sequence);
    // Pinned context still observes original snapshot!
    assert_eq!(
        manager
            .freeze_read_set(ctx, "agent-1", 3_300)
            .unwrap()
            .snapshot
            .sequence,
        snap.sequence
    );
}
