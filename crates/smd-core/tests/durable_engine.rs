use smd_core::{
    Clock, CommitStatus, DeterministicIds, DurableEngine, EngineConfig, EngineFailpoint, Operation,
    ProposalRequest, ReferenceConfig, ReferenceEngine, ScopeSelector, Splice,
};
use smd_markdown::BlockKind;
use smd_types::{BlockId, Dialect, DocumentId, ErrorKind, Revision, WorkspaceId};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

struct ManualClock(AtomicU64);

impl ManualClock {
    fn new(start: u64) -> Arc<Self> {
        Arc::new(Self(AtomicU64::new(start)))
    }
    fn advance(&self, delta: u64) {
        self.0.fetch_add(delta, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_millis(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

struct SharedClock(Arc<ManualClock>);
impl Clock for SharedClock {
    fn now_millis(&self) -> u64 {
        self.0.now_millis()
    }
}

fn create_doc(
    engine: &DurableEngine,
    principal: &str,
    path: &str,
    markdown: &str,
) -> (DocumentId, Revision) {
    let (lease, _) = engine.open_context(principal, None, None, false).unwrap();
    let (cat_rev, _) = engine.observe_catalog(lease.context_id, principal).unwrap();
    let prop = engine
        .propose(
            principal,
            ProposalRequest {
                context_id: lease.context_id,
                operations: vec![Operation::CreateDocument {
                    path: path.into(),
                    expected_catalog: cat_rev,
                    dialect: Dialect::CommonMark,
                    markdown: markdown.into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    let outcome = engine
        .commit(principal, prop.proposal_id, &prop.commit_ticket)
        .unwrap();
    assert_eq!(outcome.status, CommitStatus::Accepted);
    assert!(outcome.durable);
    engine.close_context(lease.context_id);
    (outcome.created_documents[0], outcome.snapshot.revision())
}

fn find_block_by_prefix(
    engine: &DurableEngine,
    doc_id: DocumentId,
    kind: BlockKind,
    prefix: &str,
) -> (BlockId, Revision, Revision) {
    let snap = engine.latest_snapshot().unwrap();
    let loaded = engine.load_document(&snap, doc_id).unwrap();
    for &bid in &loaded.block_order {
        let meta = loaded.blocks.get(&bid).unwrap();
        if meta.kind == kind {
            let (_, _, text) = loaded.read_block_source(bid).unwrap();
            if text.starts_with(prefix) {
                return (bid, meta.source_revision, meta.placement_revision);
            }
        }
    }
    panic!("block {kind:?} starting with {prefix:?} not found");
}

#[test]
fn all_nine_mutation_shapes_noop_tombstones_and_restart_durability() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let clock = ManualClock::new(10_000);
    let ws_id = WorkspaceId::new();

    let (doc1, doc2, para_id, moved_sec_id, deleted_sec_id) = {
        let engine = DurableEngine::create_with_sources(
            &db_path,
            ws_id,
            EngineConfig::default(),
            clock.clone(),
            Box::new(DeterministicIds::new(1)),
        )
        .unwrap();

        // 1. CreateDocument
        let (doc1, _) = create_doc(
            &engine,
            "alice",
            "docs/guide.md",
            "# Guide\n\nIntro text.\n\n## Alpha\n\nAlpha body.\n\n## Beta\n\nBeta body.\n",
        );
        let (doc2, _) = create_doc(&engine, "alice", "docs/temp.md", "# Temp\n\nDisposable.\n");

        // 2. ReplaceBlock + byte-identical NoChange check
        let (para_id, para_src_rev, _) =
            find_block_by_prefix(&engine, doc1, BlockKind::Paragraph, "Intro");
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let noop_prop = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::ReplaceBlock {
                        document_id: doc1,
                        block_id: para_id,
                        expected_source: para_src_rev,
                        expected_kind: "paragraph".into(),
                        markdown: "Intro text.".into(),
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        let noop_out = engine
            .commit("alice", noop_prop.proposal_id, &noop_prop.commit_ticket)
            .unwrap();
        assert_eq!(noop_out.status, CommitStatus::NoChange);
        assert_eq!(noop_out.snapshot.sequence.get(), 2);

        let replace_prop = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::ReplaceBlock {
                        document_id: doc1,
                        block_id: para_id,
                        expected_source: para_src_rev,
                        expected_kind: "paragraph".into(),
                        markdown: "Updated intro.".into(),
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        let replace_out = engine
            .commit(
                "alice",
                replace_prop.proposal_id,
                &replace_prop.commit_ticket,
            )
            .unwrap();
        assert_eq!(replace_out.status, CommitStatus::Accepted);
        assert_eq!(replace_out.snapshot.sequence.get(), 3);
        engine.close_context(lease.context_id);

        // 3. InsertSection (under "# Guide")
        let snap = engine.latest_snapshot().unwrap();
        let loaded = engine.load_document(&snap, doc1).unwrap();
        let guide_sec = loaded.section_order[0];
        let alpha_sec = loaded.section_order[1];
        let beta_sec = loaded.section_order[2];
        let guide_mem = loaded.sections.get(&guide_sec).unwrap().membership_revision;
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let ins_prop = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::InsertSection {
                        document_id: doc1,
                        expected_membership: guide_mem,
                        parent_section_id: Some(guide_sec),
                        before_section_id: Some(beta_sec),
                        markdown: "## Middle\n\nMiddle body.\n\n".into(),
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        engine
            .commit("alice", ins_prop.proposal_id, &ins_prop.commit_ticket)
            .unwrap();
        engine.close_context(lease.context_id);

        // 4. ReplaceSection (replace Alpha section)
        let snap = engine.latest_snapshot().unwrap();
        let loaded = engine.load_document(&snap, doc1).unwrap();
        let alpha_content = loaded.sections.get(&alpha_sec).unwrap().content_revision;
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let rep_sec = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::ReplaceSection {
                        document_id: doc1,
                        section_id: alpha_sec,
                        expected_content: alpha_content,
                        expected_heading_level: 2,
                        markdown: "## Alpha Revised\n\nNew alpha.\n\n".into(),
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        engine
            .commit("alice", rep_sec.proposal_id, &rep_sec.commit_ticket)
            .unwrap();
        engine.close_context(lease.context_id);

        // 5. MoveSection (move Beta before Alpha Revised)
        let snap = engine.latest_snapshot().unwrap();
        let loaded = engine.load_document(&snap, doc1).unwrap();
        let beta_meta = loaded.sections.get(&beta_sec).unwrap().clone();
        let guide_mem = loaded.sections.get(&guide_sec).unwrap().membership_revision;
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let mv_prop = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::MoveSection {
                        document_id: doc1,
                        section_id: beta_sec,
                        expected_content: beta_meta.content_revision,
                        expected_placement: beta_meta.placement_revision,
                        expected_membership: guide_mem,
                        parent_section_id: Some(guide_sec),
                        before_section_id: Some(alpha_sec),
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        engine
            .commit("alice", mv_prop.proposal_id, &mv_prop.commit_ticket)
            .unwrap();
        engine.close_context(lease.context_id);

        // 6. DeleteSection (delete Alpha Revised -> tombstones alpha_sec!)
        let snap = engine.latest_snapshot().unwrap();
        let loaded = engine.load_document(&snap, doc1).unwrap();
        let alpha_meta = loaded.sections.get(&alpha_sec).unwrap().clone();
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let del_sec = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::DeleteSection {
                        document_id: doc1,
                        section_id: alpha_sec,
                        expected_content: alpha_meta.content_revision,
                        expected_placement: alpha_meta.placement_revision,
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        engine
            .commit("alice", del_sec.proposal_id, &del_sec.commit_ticket)
            .unwrap();
        engine.close_context(lease.context_id);

        // 7. SpliceSource (append trailing note)
        let snap = engine.latest_snapshot().unwrap();
        let doc1_entry = snap.document_entry(doc1).unwrap();
        let loaded = engine.load_document(&snap, doc1).unwrap();
        let end = loaded.source.len();
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let splice_prop = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::SpliceSource {
                        document_id: doc1,
                        expected_document_source: doc1_entry.source_revision,
                        allow_document_restructure: true,
                        splices: vec![Splice {
                            start: end,
                            end,
                            markdown: "\nTail note.\n".into(),
                        }],
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        engine
            .commit("alice", splice_prop.proposal_id, &splice_prop.commit_ticket)
            .unwrap();
        engine.close_context(lease.context_id);

        // 8. RenameDocument (doc1 -> docs/manual.md)
        let snap = engine.latest_snapshot().unwrap();
        let doc1_entry = snap.document_entry(doc1).unwrap();
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let ren_prop = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::RenameDocument {
                        document_id: doc1,
                        expected_path: doc1_entry.path_revision,
                        expected_catalog: snap.catalog_revision,
                        new_path: "docs/manual.md".into(),
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        engine
            .commit("alice", ren_prop.proposal_id, &ren_prop.commit_ticket)
            .unwrap();
        engine.close_context(lease.context_id);

        // 9. DeleteDocument (doc2)
        let snap = engine.latest_snapshot().unwrap();
        let doc2_entry = snap.document_entry(doc2).unwrap();
        let (lease, _) = engine.open_context("alice", None, None, false).unwrap();
        let del_doc = engine
            .propose(
                "alice",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![Operation::DeleteDocument {
                        document_id: doc2,
                        expected_source: doc2_entry.source_revision,
                        expected_path: doc2_entry.path_revision,
                        expected_catalog: snap.catalog_revision,
                    }],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        engine
            .commit("alice", del_doc.proposal_id, &del_doc.commit_ticket)
            .unwrap();
        engine.close_context(lease.context_id);

        (doc1, doc2, para_id, beta_sec, alpha_sec)
    };

    // Reopen fresh DurableEngine from SQLite and verify exact state, tombstones, and IDs!
    let reopened = DurableEngine::open_with_sources(
        &db_path,
        EngineConfig::default(),
        clock,
        Box::new(DeterministicIds::new(99)),
    )
    .unwrap();
    let snap = reopened.latest_snapshot().unwrap();
    assert_eq!(snap.sequence.get(), 10);
    assert_eq!(snap.resolve_path_key("docs/manual.md"), Some(doc1));
    assert_eq!(snap.resolve_path_key("docs/guide.md"), None);
    assert!(snap.document_entry(doc2).is_none());
    assert!(snap.is_tombstoned(deleted_sec_id));

    let loaded = reopened.load_document(&snap, doc1).unwrap();
    let (_, _, para_text) = loaded.read_block_source(para_id).unwrap();
    assert_eq!(para_text, "Updated intro.");
    assert!(loaded.sections.get(&moved_sec_id).is_some());
    assert!(loaded.sections.get(&deleted_sec_id).is_none());
    assert!(loaded.source.to_source().ends_with("Tail note.\n"));
}

#[test]
fn stale_premise_independent_cross_doc_and_bounded_same_doc_reprepare() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.sqlite");
    let clock = ManualClock::new(10_000);
    let engine = DurableEngine::create_with_sources(
        &db_path,
        WorkspaceId::new(),
        EngineConfig::default(),
        clock,
        Box::new(DeterministicIds::new(7)),
    )
    .unwrap();

    let (req_doc, _) = create_doc(
        &engine,
        "alice",
        "requirements.md",
        "# Requirements\n\nTimeout is 30s.\n",
    );
    let (run_doc, _) = create_doc(
        &engine,
        "alice",
        "runbook.md",
        "# Runbook\n\nWait 30s.\n\nSecond paragraph.\n",
    );

    // --- Case A: Stale read premise rejects untouched write target and replays conflict ---
    let (req_p, req_rev, _) =
        find_block_by_prefix(&engine, req_doc, BlockKind::Paragraph, "Timeout");
    let (run_p1, run_p1_rev, _) =
        find_block_by_prefix(&engine, run_doc, BlockKind::Paragraph, "Wait");
    let (ctx_a, _) = engine.open_context("agent-a", None, None, false).unwrap();
    engine
        .read_block(ctx_a.context_id, "agent-a", req_doc, req_p, false)
        .unwrap();
    engine
        .read_block(ctx_a.context_id, "agent-a", run_doc, run_p1, false)
        .unwrap();
    let stale_prop = engine
        .propose(
            "agent-a",
            ProposalRequest {
                context_id: ctx_a.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: run_doc,
                    block_id: run_p1,
                    expected_source: run_p1_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Wait up to 30s.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();

    // Agent B updates requirements.md while Agent A's proposal is pending.
    let (ctx_b, _) = engine.open_context("agent-b", None, None, false).unwrap();
    let req_change = engine
        .propose(
            "agent-b",
            ProposalRequest {
                context_id: ctx_b.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: req_doc,
                    block_id: req_p,
                    expected_source: req_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Timeout is 5s.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    engine
        .commit("agent-b", req_change.proposal_id, &req_change.commit_ticket)
        .unwrap();

    // Agent A fails STALE_READ, and retrying the same ticket replays STALE_READ!
    let err1 = engine
        .commit("agent-a", stale_prop.proposal_id, &stale_prop.commit_ticket)
        .unwrap_err();
    assert_eq!(err1.kind, ErrorKind::StaleRead);
    let err2 = engine
        .commit("agent-a", stale_prop.proposal_id, &stale_prop.commit_ticket)
        .unwrap_err();
    assert_eq!(err2.kind, ErrorKind::StaleRead);

    // --- Case B: Independent cross-document commit between prepare and writer lock needs 0 reprepares ---
    let (run_p1, run_p1_rev, _) =
        find_block_by_prefix(&engine, run_doc, BlockKind::Paragraph, "Wait");
    let (req_p, req_rev, _) =
        find_block_by_prefix(&engine, req_doc, BlockKind::Paragraph, "Timeout");
    let (ctx1, _) = engine.open_context("agent-1", None, None, false).unwrap();
    let p_run = engine
        .propose(
            "agent-1",
            ProposalRequest {
                context_id: ctx1.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: run_doc,
                    block_id: run_p1,
                    expected_source: run_p1_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Wait 5s.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    let (ctx2, _) = engine.open_context("agent-2", None, None, false).unwrap();
    let p_req = engine
        .propose(
            "agent-2",
            ProposalRequest {
                context_id: ctx2.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: req_doc,
                    block_id: req_p,
                    expected_source: req_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Timeout is 10s.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();

    let out_run = engine
        .commit_with_interleave(
            "agent-1",
            p_run.proposal_id,
            &p_run.commit_ticket,
            |attempt| {
                if attempt == 0 {
                    // Commit unrelated document right after prepare and before writer lock!
                    engine
                        .commit("agent-2", p_req.proposal_id, &p_req.commit_ticket)
                        .unwrap();
                }
            },
        )
        .unwrap();
    assert_eq!(out_run.status, CommitStatus::Accepted);
    assert_eq!(
        out_run.reprepares, 0,
        "unrelated document change must not require re-preparation"
    );

    // --- Case C: Independent edit to another paragraph in the SAME document triggers bounded reprepare ---
    let (run_p1, run_p1_rev, _) =
        find_block_by_prefix(&engine, run_doc, BlockKind::Paragraph, "Wait");
    let (run_p2, run_p2_rev, _) =
        find_block_by_prefix(&engine, run_doc, BlockKind::Paragraph, "Second");
    let (ctx3, _) = engine.open_context("agent-3", None, None, false).unwrap();
    let p_p1 = engine
        .propose(
            "agent-3",
            ProposalRequest {
                context_id: ctx3.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: run_doc,
                    block_id: run_p1,
                    expected_source: run_p1_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Wait 10s.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    let (ctx4, _) = engine.open_context("agent-4", None, None, false).unwrap();
    let p_p2 = engine
        .propose(
            "agent-4",
            ProposalRequest {
                context_id: ctx4.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: run_doc,
                    block_id: run_p2,
                    expected_source: run_p2_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Second paragraph updated.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();

    let out_p1 = engine
        .commit_with_interleave(
            "agent-3",
            p_p1.proposal_id,
            &p_p1.commit_ticket,
            |attempt| {
                if attempt == 0 {
                    // Interleave independent edit to paragraph 2 of the SAME document!
                    engine
                        .commit("agent-4", p_p2.proposal_id, &p_p2.commit_ticket)
                        .unwrap();
                }
            },
        )
        .unwrap();
    assert_eq!(out_p1.status, CommitStatus::Accepted);
    assert_eq!(out_p1.reprepares, 1);
    let final_snap = engine.latest_snapshot().unwrap();
    let final_text = engine
        .load_document(&final_snap, run_doc)
        .unwrap()
        .source
        .to_source();
    assert!(final_text.contains("Wait 10s."));
    assert!(final_text.contains("Second paragraph updated."));

    // --- Case D: Exceeding max_reprepares (2) returns transient PREPARATION_RETRY without consuming ticket ---
    let (run_p1, run_p1_rev, _) =
        find_block_by_prefix(&engine, run_doc, BlockKind::Paragraph, "Wait");
    let (ctx5, _) = engine.open_context("agent-5", None, None, false).unwrap();
    let p_retry = engine
        .propose(
            "agent-5",
            ProposalRequest {
                context_id: ctx5.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: run_doc,
                    block_id: run_p1,
                    expected_source: run_p1_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Wait 15s.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();

    let transient = engine
        .commit_with_interleave(
            "agent-5",
            p_retry.proposal_id,
            &p_retry.commit_ticket,
            |attempt| {
                // Interleave an independent edit to paragraph 2 on ALL 3 attempts (0, 1, 2)!
                let (p2_id, p2_rev, _) =
                    find_block_by_prefix(&engine, run_doc, BlockKind::Paragraph, "Second");
                let (c, _) = engine
                    .open_context("interleaver", None, None, false)
                    .unwrap();
                let p = engine
                    .propose(
                        "interleaver",
                        ProposalRequest {
                            context_id: c.context_id,
                            operations: vec![Operation::ReplaceBlock {
                                document_id: run_doc,
                                block_id: p2_id,
                                expected_source: p2_rev,
                                expected_kind: "paragraph".into(),
                                markdown: format!("Second churn {attempt}."),
                            }],
                            additional_preconditions: vec![],
                            parent_proposal_id: None,
                            proposal_ticket: None,
                        },
                    )
                    .unwrap();
                engine
                    .commit("interleaver", p.proposal_id, &p.commit_ticket)
                    .unwrap();
                engine.close_context(c.context_id);
            },
        )
        .unwrap_err();
    assert_eq!(transient.kind, ErrorKind::PreparationRetry);

    // Same ticket was NOT consumed: clean retry now succeeds!
    let succeeded = engine
        .commit("agent-5", p_retry.proposal_id, &p_retry.commit_ticket)
        .unwrap();
    assert_eq!(succeeded.status, CommitStatus::Accepted);
    assert!(!succeeded.replayed);
}

#[test]
fn crash_boundaries_persist_before_publish_recovery_events_and_proposal_ticket_replay() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("crash.sqlite");
    let clock = ManualClock::new(20_000);
    let engine = DurableEngine::create_with_sources(
        &db_path,
        WorkspaceId::new(),
        EngineConfig::default(),
        clock.clone(),
        Box::new(DeterministicIds::new(11)),
    )
    .unwrap();

    let (doc_id, _) = create_doc(&engine, "alice", "a.md", "# Title\n\nV1.\n");
    let initial_cursor = engine.changes(None, 100).unwrap().next_cursor;
    assert_eq!(initial_cursor.sequence.get(), 1);

    // 1. Proposal ticket replay still works AFTER context expires!
    let (lease, prop_ticket) = engine
        .open_context("alice", None, Some(1_000), true)
        .unwrap();
    let (p_id, p_rev, _) = find_block_by_prefix(&engine, doc_id, BlockKind::Paragraph, "V1");
    let req = ProposalRequest {
        context_id: lease.context_id,
        operations: vec![Operation::ReplaceBlock {
            document_id: doc_id,
            block_id: p_id,
            expected_source: p_rev,
            expected_kind: "paragraph".into(),
            markdown: "V2.".into(),
        }],
        additional_preconditions: vec![],
        parent_proposal_id: None,
        proposal_ticket: prop_ticket,
    };
    let receipt1 = engine.propose("alice", req.clone()).unwrap();
    assert!(!receipt1.replayed);
    clock.advance(5_000); // Context lease expired!
    let receipt2 = engine.propose("alice", req).unwrap();
    assert!(receipt2.replayed);
    assert_eq!(receipt2.proposal_id, receipt1.proposal_id);
    assert_eq!(receipt2.commit_ticket, receipt1.commit_ticket);

    // 2. Crash BEFORE persist: nothing committed, zero events emitted, retry succeeds later.
    engine.faults().arm_once(EngineFailpoint::BeforePersist);
    let err = engine
        .commit("alice", receipt1.proposal_id, &receipt1.commit_ticket)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::StoreUnavailable);
    assert_eq!(engine.latest_snapshot().unwrap().sequence.get(), 1);
    assert!(
        engine
            .changes(Some(initial_cursor), 100)
            .unwrap()
            .events
            .is_empty()
    );

    // 3. Crash AFTER durable SQLite persist, BEFORE atomic root publication!
    engine
        .faults()
        .arm_once(EngineFailpoint::AfterPersistBeforePublish);
    let err = engine
        .commit("alice", receipt1.proposal_id, &receipt1.commit_ticket)
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::RecoveryRequired);
    assert!(engine.is_admission_halted());
    // Latest reads fail closed while halted!
    assert_eq!(
        engine.latest_snapshot().unwrap_err().kind,
        ErrorKind::RecoveryRequired
    );
    // Recover reloads committed durable root from SQLite and clears halted state!
    let recovered_snap = engine.recover().unwrap();
    assert_eq!(recovered_snap.sequence.get(), 2);
    assert!(!engine.is_admission_halted());
    // Retrying the exact same ticket replays original Accepted outcome without advancing sequence!
    let replayed = engine
        .commit("alice", receipt1.proposal_id, &receipt1.commit_ticket)
        .unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.status, CommitStatus::Accepted);
    assert_eq!(replayed.snapshot.sequence.get(), 2);
    assert_eq!(engine.latest_snapshot().unwrap().sequence.get(), 2);

    // 4. Crash AFTER publication, BEFORE returning response to caller!
    let cursor_after_recover = engine.changes(None, 100).unwrap().next_cursor;
    let (p_id, p_rev, _) = find_block_by_prefix(&engine, doc_id, BlockKind::Paragraph, "V2");
    let (lease2, _) = engine.open_context("alice", None, None, false).unwrap();
    let prop3 = engine
        .propose(
            "alice",
            ProposalRequest {
                context_id: lease2.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: doc_id,
                    block_id: p_id,
                    expected_source: p_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "V3.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    engine
        .faults()
        .arm_once(EngineFailpoint::AfterPublishBeforeResponse);
    let lost = engine
        .commit("alice", prop3.proposal_id, &prop3.commit_ticket)
        .unwrap_err();
    assert_eq!(lost.kind, ErrorKind::StoreUnavailable);
    // Publication & post-acceptance event DID happen!
    let page = engine.changes(Some(cursor_after_recover), 100).unwrap();
    assert_eq!(page.events.len(), 1);
    assert_eq!(page.events[0].sequence.get(), 3);
    assert_eq!(page.events[0].touched_documents, vec![doc_id]);

    // Retry with same ticket after full restart returns original Accepted outcome with replayed=true!
    drop(engine);
    let reopened = DurableEngine::open_with_sources(
        &db_path,
        EngineConfig::default(),
        clock,
        Box::new(DeterministicIds::new(12)),
    )
    .unwrap();
    let replayed3 = reopened
        .commit("alice", prop3.proposal_id, &prop3.commit_ticket)
        .unwrap();
    assert!(replayed3.replayed);
    assert_eq!(replayed3.status, CommitStatus::Accepted);
    assert_eq!(replayed3.snapshot.sequence.get(), 3);
}

#[test]
fn multi_document_transaction_publishes_atomically_to_concurrent_readers() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("atomic.sqlite");
    let engine = Arc::new(
        DurableEngine::create(&db_path, WorkspaceId::new(), EngineConfig::default()).unwrap(),
    );

    let (doc_a, _) = create_doc(&engine, "alice", "a.md", "# A\n\nVal 0.\n");
    let (doc_b, _) = create_doc(&engine, "alice", "b.md", "# B\n\nVal 0.\n");

    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reader_engine = Arc::clone(&engine);
    let reader_stop = Arc::clone(&stop);
    let reader = std::thread::spawn(move || {
        let mut observed = 0usize;
        while !reader_stop.load(Ordering::Acquire) {
            let snap = reader_engine.latest_snapshot().unwrap();
            let a = reader_engine
                .load_document(&snap, doc_a)
                .unwrap()
                .source
                .to_source();
            let b = reader_engine
                .load_document(&snap, doc_b)
                .unwrap()
                .source
                .to_source();
            // Readers MUST NEVER observe half a multi-document transaction!
            let a_val = a.lines().last().unwrap();
            let b_val = b.lines().last().unwrap();
            assert_eq!(
                a_val, b_val,
                "observed torn multi-document snapshot: {a_val} vs {b_val}"
            );
            observed += 1;
        }
        observed
    });

    for step in 1..=10 {
        let (pa, pa_rev, _) = find_block_by_prefix(&engine, doc_a, BlockKind::Paragraph, "Val");
        let (pb, pb_rev, _) = find_block_by_prefix(&engine, doc_b, BlockKind::Paragraph, "Val");
        let (lease, _) = engine.open_context("writer", None, None, false).unwrap();
        let prop = engine
            .propose(
                "writer",
                ProposalRequest {
                    context_id: lease.context_id,
                    operations: vec![
                        Operation::ReplaceBlock {
                            document_id: doc_a,
                            block_id: pa,
                            expected_source: pa_rev,
                            expected_kind: "paragraph".into(),
                            markdown: format!("Val {step}."),
                        },
                        Operation::ReplaceBlock {
                            document_id: doc_b,
                            block_id: pb,
                            expected_source: pb_rev,
                            expected_kind: "paragraph".into(),
                            markdown: format!("Val {step}."),
                        },
                    ],
                    additional_preconditions: vec![],
                    parent_proposal_id: None,
                    proposal_ticket: None,
                },
            )
            .unwrap();
        let out = engine
            .commit("writer", prop.proposal_id, &prop.commit_ticket)
            .unwrap();
        assert_eq!(out.changed_documents.len(), 2);
        engine.close_context(lease.context_id);
    }

    stop.store(true, Ordering::Release);
    let checks = reader.join().unwrap();
    assert!(checks > 0);
}

#[test]
fn deterministic_scheduled_trace_matches_reference_engine_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("diff.sqlite");
    let clock = ManualClock::new(100_000);

    let mut reference = ReferenceEngine::with_sources(
        ReferenceConfig::default(),
        Box::new(SharedClock(clock.clone())),
        Box::new(DeterministicIds::new(42)),
    )
    .unwrap();
    let durable = DurableEngine::create_with_sources(
        &db_path,
        WorkspaceId::new(),
        EngineConfig::default(),
        clock.clone(),
        Box::new(DeterministicIds::new(42)),
    )
    .unwrap();

    // Seed identical two-document workspace in both engines.
    let ref_d1 = reference
        .import("spec.md", "# Spec\n\nRule A.\n\nRule B.\n")
        .unwrap();
    let ref_d2 = reference
        .import("notes.md", "# Notes\n\nNote 1.\n")
        .unwrap();
    let (dur_d1, _) = create_doc(
        &durable,
        "seed",
        "spec.md",
        "# Spec\n\nRule A.\n\nRule B.\n",
    );
    let (dur_d2, _) = create_doc(&durable, "seed", "notes.md", "# Notes\n\nNote 1.\n");

    // Step 1: Two actors open contexts at seq 2; Actor 1 edits Rule A, Actor 2 edits Rule B independently!
    let ref_c1 = reference.open_context().unwrap();
    let ref_c2 = reference.open_context().unwrap();
    let (dur_c1, _) = durable.open_context("actor-1", None, None, false).unwrap();
    let (dur_c2, _) = durable.open_context("actor-2", None, None, false).unwrap();

    let ref_a = reference
        .document(ref_d1)
        .unwrap()
        .blocks
        .into_iter()
        .find(|b| b.markdown.starts_with("Rule A"))
        .unwrap();
    let ref_b = reference
        .document(ref_d1)
        .unwrap()
        .blocks
        .into_iter()
        .find(|b| b.markdown.starts_with("Rule B"))
        .unwrap();
    let (dur_a, dur_a_rev, _) =
        find_block_by_prefix(&durable, dur_d1, BlockKind::Paragraph, "Rule A");
    let (dur_b, dur_b_rev, _) =
        find_block_by_prefix(&durable, dur_d1, BlockKind::Paragraph, "Rule B");

    let ref_p1 = reference
        .propose(ProposalRequest {
            context_id: ref_c1,
            operations: vec![Operation::ReplaceBlock {
                document_id: ref_d1,
                block_id: ref_a.id,
                expected_source: ref_a.source_revision,
                expected_kind: "paragraph".into(),
                markdown: "Rule A v2.".into(),
            }],
            additional_preconditions: vec![],
            parent_proposal_id: None,
            proposal_ticket: None,
        })
        .unwrap();
    let dur_p1 = durable
        .propose(
            "actor-1",
            ProposalRequest {
                context_id: dur_c1.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: dur_d1,
                    block_id: dur_a,
                    expected_source: dur_a_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Rule A v2.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();

    let ref_p2 = reference
        .propose(ProposalRequest {
            context_id: ref_c2,
            operations: vec![Operation::ReplaceBlock {
                document_id: ref_d1,
                block_id: ref_b.id,
                expected_source: ref_b.source_revision,
                expected_kind: "paragraph".into(),
                markdown: "Rule B v2.".into(),
            }],
            additional_preconditions: vec![],
            parent_proposal_id: None,
            proposal_ticket: None,
        })
        .unwrap();
    let dur_p2 = durable
        .propose(
            "actor-2",
            ProposalRequest {
                context_id: dur_c2.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: dur_d1,
                    block_id: dur_b,
                    expected_source: dur_b_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Rule B v2.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();

    // Commit Actor 1 then Actor 2 in both engines: both MUST succeed!
    let ro1 = reference.commit(ref_p1.id, &ref_p1.commit_ticket).unwrap();
    let do1 = durable
        .commit("actor-1", dur_p1.proposal_id, &dur_p1.commit_ticket)
        .unwrap();
    assert_eq!(ro1.status, do1.status);
    assert_eq!(ro1.sequence, do1.snapshot.sequence.get());

    let ro2 = reference.commit(ref_p2.id, &ref_p2.commit_ticket).unwrap();
    let do2 = durable
        .commit("actor-2", dur_p2.proposal_id, &dur_p2.commit_ticket)
        .unwrap();
    assert_eq!(ro2.status, do2.status);
    assert_eq!(ro2.sequence, do2.snapshot.sequence.get());

    // Step 2: Actor 3 tries stale edit to Rule A (same-paragraph conflict) -> both MUST return WriteConflict!
    let ref_c3 = reference.open_context().unwrap();
    let (dur_c3, _) = durable.open_context("actor-3", None, None, false).unwrap();
    let ref_p3 = reference
        .propose(ProposalRequest {
            context_id: ref_c3,
            operations: vec![Operation::ReplaceBlock {
                document_id: ref_d1,
                block_id: ref_a.id,
                expected_source: ref_a.source_revision, // stale!
                expected_kind: "paragraph".into(),
                markdown: "Rule A conflicting.".into(),
            }],
            additional_preconditions: vec![],
            parent_proposal_id: None,
            proposal_ticket: None,
        })
        .unwrap();
    let dur_p3 = durable
        .propose(
            "actor-3",
            ProposalRequest {
                context_id: dur_c3.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: dur_d1,
                    block_id: dur_a,
                    expected_source: dur_a_rev, // stale!
                    expected_kind: "paragraph".into(),
                    markdown: "Rule A conflicting.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    assert_eq!(
        reference
            .commit(ref_p3.id, &ref_p3.commit_ticket)
            .unwrap_err()
            .kind,
        durable
            .commit("actor-3", dur_p3.proposal_id, &dur_p3.commit_ticket)
            .unwrap_err()
            .kind
    );

    // Step 3: Scope guard invalidation on DurableEngine (workspace scope observes content changes).
    let (dur_c4, _) = durable.open_context("actor-4", None, None, false).unwrap();
    durable
        .observe_scope(dur_c4.context_id, "actor-4", ScopeSelector::Workspace)
        .unwrap();
    let (n1_id, n1_rev, _) = find_block_by_prefix(&durable, dur_d2, BlockKind::Paragraph, "Note 1");
    let dur_p4 = durable
        .propose(
            "actor-4",
            ProposalRequest {
                context_id: dur_c4.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: dur_d2,
                    block_id: n1_id,
                    expected_source: n1_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Note 1 guarded.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    // Concurrent edit to spec.md advances workspace_content_revision -> guarded proposal fails STALE_READ!
    let (dur_a_now, dur_a_now_rev, _) =
        find_block_by_prefix(&durable, dur_d1, BlockKind::Paragraph, "Rule A");
    let (dur_c5, _) = durable.open_context("actor-5", None, None, false).unwrap();
    let dur_p5 = durable
        .propose(
            "actor-5",
            ProposalRequest {
                context_id: dur_c5.context_id,
                operations: vec![Operation::ReplaceBlock {
                    document_id: dur_d1,
                    block_id: dur_a_now,
                    expected_source: dur_a_now_rev,
                    expected_kind: "paragraph".into(),
                    markdown: "Rule A v3.".into(),
                }],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .unwrap();
    durable
        .commit("actor-5", dur_p5.proposal_id, &dur_p5.commit_ticket)
        .unwrap();
    let scope_conflict = durable
        .commit("actor-4", dur_p4.proposal_id, &dur_p4.commit_ticket)
        .unwrap_err();
    assert_eq!(scope_conflict.kind, ErrorKind::StaleRead);

    // Final documents in reference vs durable after matching step 1–2 edits agree exactly.
    let dur_snap = durable.latest_snapshot().unwrap();
    let dur_d2_src = durable
        .load_document(&dur_snap, dur_d2)
        .unwrap()
        .source
        .to_source();
    assert_eq!(reference.document(ref_d2).unwrap().markdown, dur_d2_src);
    let dur_d1_src = durable
        .load_document(&dur_snap, dur_d1)
        .unwrap()
        .source
        .to_source();
    assert!(dur_d1_src.contains("Rule A v3."));
    assert!(dur_d1_src.contains("Rule B v2."));
}

const GUARDED: &str = "# Policy\n\nIntro.\n\n## Alpha\n\nAlpha body.\n\n### Detail\n\nDetail body.\n\n## Beta\n\nBeta body.\n";

fn guard_engine(path: &std::path::Path) -> DurableEngine {
    DurableEngine::create_with_sources(
        path,
        WorkspaceId::new(),
        EngineConfig::default(),
        ManualClock::new(10_000),
        Box::new(DeterministicIds::new(7)),
    )
    .unwrap()
}

fn section_by_title(
    engine: &DurableEngine,
    doc: DocumentId,
    title: &str,
) -> smd_core::snapshot::SectionMeta {
    let snapshot = engine.latest_snapshot().unwrap();
    let loaded = engine.load_document(&snapshot, doc).unwrap();
    loaded
        .section_order
        .iter()
        .map(|id| loaded.sections.get(id).unwrap())
        .find(|section| section.title == title)
        .unwrap_or_else(|| panic!("section {title:?} not found"))
        .clone()
}

fn open(engine: &DurableEngine, principal: &str) -> smd_types::ContextId {
    engine
        .open_context(principal, None, None, false)
        .unwrap()
        .0
        .context_id
}

/// Propose and commit in one step, so that a stale dependency surfaces as the returned error.
fn submit(
    engine: &DurableEngine,
    principal: &str,
    context_id: smd_types::ContextId,
    operation: Operation,
) -> Result<CommitStatus, ErrorKind> {
    let proposal = engine
        .propose(
            principal,
            ProposalRequest {
                context_id,
                operations: vec![operation],
                additional_preconditions: vec![],
                parent_proposal_id: None,
                proposal_ticket: None,
            },
        )
        .map_err(|error| error.kind)?;
    engine
        .commit(principal, proposal.proposal_id, &proposal.commit_ticket)
        .map(|outcome| outcome.status)
        .map_err(|error| error.kind)
}

fn replace_paragraph(
    engine: &DurableEngine,
    document_id: DocumentId,
    prefix: &str,
    markdown: &str,
) -> Operation {
    let (block_id, expected_source, _) =
        find_block_by_prefix(engine, document_id, BlockKind::Paragraph, prefix);
    Operation::ReplaceBlock {
        document_id,
        block_id,
        expected_source,
        expected_kind: "paragraph".into(),
        markdown: markdown.into(),
    }
}

fn insert_under(
    engine: &DurableEngine,
    document_id: DocumentId,
    parent: &str,
    markdown: &str,
) -> Operation {
    let parent = section_by_title(engine, document_id, parent);
    Operation::InsertSection {
        document_id,
        expected_membership: parent.membership_revision,
        parent_section_id: Some(parent.heading_id),
        before_section_id: None,
        markdown: markdown.into(),
    }
}

/// Commit `operation` from a second context while `reader` still holds its observations.
fn interleave(engine: &DurableEngine, operation: Operation) {
    let context = open(engine, "other");
    assert_eq!(
        submit(engine, "other", context, operation),
        Ok(CommitStatus::Accepted)
    );
}

#[test]
fn outline_read_rejects_a_section_nested_after_the_read() {
    let dir = tempfile::tempdir().unwrap();
    let engine = guard_engine(&dir.path().join("state.sqlite"));
    let (policy, _) = create_doc(&engine, "seed", "policy.md", GUARDED);
    let (runbook, _) = create_doc(&engine, "seed", "runbook.md", "# Run\n\nStep one.\n");

    let reader = open(&engine, "reader");
    let outline = engine
        .read_outline(reader, "reader", policy, 6, 100)
        .unwrap();
    assert!(!outline.omitted);
    let edit = replace_paragraph(&engine, runbook, "Step", "Step two.");

    interleave(
        &engine,
        insert_under(&engine, policy, "Policy", "## Limits\n\nNever retry.\n"),
    );
    assert_eq!(
        submit(&engine, "reader", reader, edit),
        Err(ErrorKind::StaleRead)
    );
}

/// Promoting an omitted heading keeps its ID and parent but adds it to a depth-limited outline.
#[test]
fn depth_limited_outline_read_rejects_a_heading_promoted_into_view() {
    let dir = tempfile::tempdir().unwrap();
    let engine = guard_engine(&dir.path().join("state.sqlite"));
    let (policy, _) = create_doc(
        &engine,
        "seed",
        "policy.md",
        "# Policy\n\nIntro.\n\n#### Limits\n\nNever retry.\n",
    );
    let (runbook, _) = create_doc(&engine, "seed", "runbook.md", "# Run\n\nStep one.\n");

    let reader = open(&engine, "reader");
    let outline = engine
        .read_outline(reader, "reader", policy, 2, 100)
        .unwrap();
    assert!(outline.omitted);
    assert_eq!(outline.items.len(), 1);
    let edit = replace_paragraph(&engine, runbook, "Step", "Step two.");

    let limits = section_by_title(&engine, policy, "Limits");
    let (block_id, expected_source, _) =
        find_block_by_prefix(&engine, policy, BlockKind::Heading, "#### Limits");
    interleave(
        &engine,
        Operation::ReplaceBlock {
            document_id: policy,
            block_id,
            expected_source,
            expected_kind: "heading".into(),
            markdown: "## Limits".into(),
        },
    );
    let promoted = section_by_title(&engine, policy, "Limits");
    assert_eq!(promoted.heading_id, limits.heading_id);
    assert_eq!(promoted.parent_heading_id, limits.parent_heading_id);
    assert_eq!(
        submit(&engine, "reader", reader, edit),
        Err(ErrorKind::StaleRead)
    );
}

#[test]
fn outline_read_survives_a_body_edit() {
    let dir = tempfile::tempdir().unwrap();
    let engine = guard_engine(&dir.path().join("state.sqlite"));
    let (policy, _) = create_doc(&engine, "seed", "policy.md", GUARDED);
    let (runbook, _) = create_doc(&engine, "seed", "runbook.md", "# Run\n\nStep one.\n");

    let reader = open(&engine, "reader");
    engine
        .read_outline(reader, "reader", policy, 6, 100)
        .unwrap();
    let edit = replace_paragraph(&engine, runbook, "Step", "Step two.");

    interleave(
        &engine,
        replace_paragraph(&engine, policy, "Beta body", "Beta revised."),
    );
    assert_eq!(
        submit(&engine, "reader", reader, edit),
        Ok(CommitStatus::Accepted)
    );
}

/// Read section `read`, let another context change `changed`, then commit an unrelated edit.
fn section_read_outcome(read: &str, changed: &str) -> Result<CommitStatus, ErrorKind> {
    let dir = tempfile::tempdir().unwrap();
    let engine = guard_engine(&dir.path().join("state.sqlite"));
    let (policy, _) = create_doc(&engine, "seed", "policy.md", GUARDED);
    let (runbook, _) = create_doc(&engine, "seed", "runbook.md", "# Run\n\nStep one.\n");

    let reader = open(&engine, "reader");
    let section = section_by_title(&engine, policy, read);
    engine
        .read_section(reader, "reader", policy, section.heading_id)
        .unwrap();
    let edit = replace_paragraph(&engine, runbook, "Step", "Step two.");

    interleave(
        &engine,
        replace_paragraph(&engine, policy, changed, "Replaced body."),
    );
    submit(&engine, "reader", reader, edit)
}

#[test]
fn section_read_survives_an_edit_to_a_sibling_section() {
    assert_eq!(
        section_read_outcome("Alpha", "Beta body"),
        Ok(CommitStatus::Accepted)
    );
    assert_eq!(
        section_read_outcome("Beta", "Alpha body"),
        Ok(CommitStatus::Accepted)
    );
}

#[test]
fn section_read_rejects_an_edit_inside_the_section_or_its_descendants() {
    for (read, changed) in [
        ("Alpha", "Alpha body"),
        ("Alpha", "Detail body"),
        ("Policy", "Beta body"),
    ] {
        assert_eq!(
            section_read_outcome(read, changed),
            Err(ErrorKind::StaleRead),
            "read {read}, changed {changed}"
        );
    }
}

/// `section.content` must advance exactly when the text, level or parent of a section changes,
/// and the stored value must match after a restart.
#[test]
fn section_revisions_advance_exactly_with_section_text_and_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.sqlite");
    let engine = guard_engine(&path);
    let (policy, _) = create_doc(&engine, "seed", "policy.md", GUARDED);

    type Seen = std::collections::BTreeMap<BlockId, (Revision, u8, Option<BlockId>, String)>;
    let observe = |engine: &DurableEngine| -> Seen {
        let snapshot = engine.latest_snapshot().unwrap();
        let loaded = engine.load_document(&snapshot, policy).unwrap();
        loaded
            .section_order
            .iter()
            .map(|id| {
                let (meta, text) = loaded.read_section_source(*id).unwrap();
                let shape = (meta.content_revision, meta.level, meta.parent_heading_id);
                (*id, (shape.0, shape.1, shape.2, text.to_string()))
            })
            .collect()
    };

    let edits: [&dyn Fn() -> Operation; 4] = [
        &|| replace_paragraph(&engine, policy, "Beta body", "Beta revised."),
        &|| replace_paragraph(&engine, policy, "Detail body", "Detail revised, longer."),
        &|| insert_under(&engine, policy, "Beta", "### Limits\n\nNever retry.\n"),
        &|| replace_paragraph(&engine, policy, "Intro", "New intro."),
    ];
    for (step, edit) in edits.iter().enumerate() {
        let before = observe(&engine);
        interleave(&engine, edit());
        let after = observe(&engine);
        let mut unchanged = 0;
        for (id, old) in &before {
            let new = &after[id];
            let same = (old.1, old.2, &old.3) == (new.1, new.2, &new.3);
            assert_eq!(same, old.0 == new.0, "step {step}, section {:?}", old.3);
            unchanged += usize::from(same);
        }
        assert!(unchanged > 0, "step {step} must leave some section alone");
    }

    let before = observe(&engine);
    drop(engine);
    let reopened = DurableEngine::open_with_sources(
        &path,
        EngineConfig::default(),
        ManualClock::new(20_000),
        Box::new(DeterministicIds::new(8)),
    )
    .unwrap();
    assert_eq!(observe(&reopened), before);
}
