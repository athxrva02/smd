use smd_core::{
    Clock, CommitStatus, DependencyKind, DeterministicIds, Operation, Precondition,
    ProposalRequest, ReferenceConfig, ReferenceEngine, Splice,
};
use smd_markdown::BlockKind;
use smd_types::{ContextId, Dialect, DocumentId, ErrorKind};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

fn engine() -> ReferenceEngine {
    ReferenceEngine::with_sources(
        ReferenceConfig::default(),
        Box::new(FixedClock),
        Box::new(DeterministicIds::new(7)),
    )
    .unwrap()
}
struct FixedClock;
impl Clock for FixedClock {
    fn now_millis(&self) -> u64 {
        100
    }
}

fn request(context_id: ContextId, operations: Vec<Operation>) -> ProposalRequest {
    ProposalRequest {
        context_id,
        operations,
        additional_preconditions: vec![],
        parent_proposal_id: None,
        proposal_ticket: None,
    }
}
fn commit(
    engine: &mut ReferenceEngine,
    context: ContextId,
    ops: Vec<Operation>,
) -> smd_types::Result<smd_core::CommitOutcome> {
    let proposal = engine.propose(request(context, ops))?;
    engine.commit(proposal.id, &proposal.commit_ticket)
}
fn paragraph(engine: &ReferenceEngine, doc: DocumentId, text: &str) -> smd_core::BlockView {
    engine
        .document(doc)
        .unwrap()
        .blocks
        .into_iter()
        .find(|block| block.kind == BlockKind::Paragraph && block.markdown.contains(text))
        .unwrap()
}
fn replace(doc: DocumentId, block: &smd_core::BlockView, text: &str) -> Operation {
    // Fixture strings use line notation; newline trivia belongs outside a raw block.
    Operation::ReplaceBlock {
        document_id: doc,
        block_id: block.id,
        expected_source: block.source_revision,
        expected_kind: "paragraph".into(),
        markdown: text.trim_end_matches('\n').into(),
    }
}

#[test]
fn import_and_context_reads_preserve_exact_source() {
    let mut engine = engine();
    let source = "\u{feff}# Heading\r\n\r\nCafé 😀  \r\n\r\n```x\r\nraw\r\n```";
    let doc = engine.import("docs/notes.md", source).unwrap();
    let context = engine.open_context().unwrap();
    assert_eq!(engine.read_document(context, doc).unwrap().markdown, source);
    assert_eq!(engine.document(doc).unwrap().markdown, source);
}

#[test]
fn context_remains_pinned_after_commit() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "Old.\n").unwrap();
    let stale = engine.open_context().unwrap();
    let writer = engine.open_context().unwrap();
    let block = paragraph(&engine, doc, "Old");
    commit(&mut engine, writer, vec![replace(doc, &block, "New.\n")]).unwrap();
    assert_eq!(engine.read_document(stale, doc).unwrap().markdown, "Old.\n");
    assert_eq!(engine.document(doc).unwrap().markdown, "New.\n");
}

#[test]
fn independent_block_edits_from_one_snapshot_both_survive() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "First.\n\nSecond.\n").unwrap();
    let a = engine.open_context().unwrap();
    let b = engine.open_context().unwrap();
    let first = paragraph(&engine, doc, "First");
    let second = paragraph(&engine, doc, "Second");
    engine.read_block(a, doc, first.id, true).unwrap();
    engine.read_block(b, doc, second.id, true).unwrap();
    let pa = engine
        .propose(request(a, vec![replace(doc, &first, "Changed first.\n")]))
        .unwrap();
    let pb = engine
        .propose(request(b, vec![replace(doc, &second, "Changed second.\n")]))
        .unwrap();
    engine.commit(pa.id, &pa.commit_ticket).unwrap();
    engine.commit(pb.id, &pb.commit_ticket).unwrap();
    assert_eq!(
        engine.document(doc).unwrap().markdown,
        "Changed first.\n\nChanged second.\n"
    );
    assert_eq!(paragraph(&engine, doc, "Changed first").id, first.id);
    assert_eq!(paragraph(&engine, doc, "Changed second").id, second.id);
}

#[test]
fn same_block_conflicts_and_retry_replays_success() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "Old.\n").unwrap();
    let a = engine.open_context().unwrap();
    let b = engine.open_context().unwrap();
    let block = paragraph(&engine, doc, "Old");
    let pa = engine
        .propose(request(a, vec![replace(doc, &block, "A.\n")]))
        .unwrap();
    let pb = engine
        .propose(request(b, vec![replace(doc, &block, "B.\n")]))
        .unwrap();
    let accepted = engine.commit(pa.id, &pa.commit_ticket).unwrap();
    assert!(!accepted.durable);
    assert_eq!(accepted.status, CommitStatus::Accepted);
    let replay = engine.commit(pa.id, &pa.commit_ticket).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.sequence, accepted.sequence);
    assert_eq!(
        engine.commit(pb.id, &pb.commit_ticket).unwrap_err().kind,
        ErrorKind::WriteConflict
    );
    assert_eq!(
        engine.commit(pb.id, &pb.commit_ticket).unwrap_err().kind,
        ErrorKind::WriteConflict
    );
    assert_eq!(engine.document(doc).unwrap().markdown, "A.\n");
}

#[test]
fn changing_a_read_premise_rejects_an_untouched_write_target() {
    let mut engine = engine();
    let requirements = engine
        .import("requirements.md", "Timeout: 30 seconds.\n")
        .unwrap();
    let runbook = engine
        .import("runbook.md", "Wait for completion.\n")
        .unwrap();
    let reader = engine.open_context().unwrap();
    let writer = engine.open_context().unwrap();
    let premise = paragraph(&engine, requirements, "Timeout");
    let target = paragraph(&engine, runbook, "Wait");
    engine
        .read_block(reader, requirements, premise.id, false)
        .unwrap();
    let proposal = engine
        .propose(request(
            reader,
            vec![replace(runbook, &target, "Wait 30 seconds.\n")],
        ))
        .unwrap();
    commit(
        &mut engine,
        writer,
        vec![replace(requirements, &premise, "Timeout: 5 seconds.\n")],
    )
    .unwrap();
    assert_eq!(
        engine
            .commit(proposal.id, &proposal.commit_ticket)
            .unwrap_err()
            .kind,
        ErrorKind::StaleRead
    );
    assert_eq!(
        engine.document(runbook).unwrap().markdown,
        "Wait for completion.\n"
    );
}

#[test]
fn multi_document_failure_does_not_publish_a_partial_commit() {
    let mut engine = engine();
    let a = engine.import("a.md", "A.\n").unwrap();
    let b = engine.import("b.md", "B.\n").unwrap();
    let context = engine.open_context().unwrap();
    let first = paragraph(&engine, a, "A");
    let second = paragraph(&engine, b, "B");
    let before = engine.sequence();
    let result = commit(
        &mut engine,
        context,
        vec![
            replace(a, &first, "Changed.\n"),
            replace(b, &second, "# Wrong kind\n"),
        ],
    );
    assert_eq!(result.unwrap_err().kind, ErrorKind::StructureChanged);
    assert_eq!(engine.sequence(), before);
    assert_eq!(engine.document(a).unwrap().markdown, "A.\n");
    assert_eq!(engine.document(b).unwrap().markdown, "B.\n");
}

#[test]
fn multi_document_success_has_one_sequence_and_snapshot() {
    let mut engine = engine();
    let a = engine.import("a.md", "A.\n").unwrap();
    let b = engine.import("b.md", "B.\n").unwrap();
    let old = engine.open_context().unwrap();
    let write = engine.open_context().unwrap();
    let first = paragraph(&engine, a, "A");
    let second = paragraph(&engine, b, "B");
    let before = engine.sequence();
    let result = commit(
        &mut engine,
        write,
        vec![
            replace(a, &first, "New A.\n"),
            replace(b, &second, "New B.\n"),
        ],
    )
    .unwrap();
    assert_eq!(result.sequence, before + 1);
    assert_eq!(result.changed_documents.len(), 2);
    assert_eq!(
        engine.document(a).unwrap().source_revision,
        engine.document(b).unwrap().source_revision
    );
    assert_eq!(engine.read_document(old, a).unwrap().markdown, "A.\n");
    assert_eq!(engine.read_document(old, b).unwrap().markdown, "B.\n");
}

#[test]
fn no_op_preserves_revision_and_sequence() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "Same.\n").unwrap();
    let context = engine.open_context().unwrap();
    let block = paragraph(&engine, doc, "Same");
    let sequence = engine.sequence();
    let result = commit(
        &mut engine,
        context,
        vec![replace(doc, &block, &block.markdown)],
    )
    .unwrap();
    assert_eq!(result.status, CommitStatus::NoChange);
    assert_eq!(engine.sequence(), sequence);
    assert_eq!(
        paragraph(&engine, doc, "Same").source_revision,
        block.source_revision
    );
}

#[test]
fn raw_splices_use_base_coordinates_and_reject_overlap() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "abcdef\n").unwrap();
    let context = engine.open_context().unwrap();
    let revision = engine.document(doc).unwrap().source_revision;
    let operation = Operation::SpliceSource {
        document_id: doc,
        expected_document_source: revision,
        allow_document_restructure: true,
        splices: vec![
            Splice {
                start: 0,
                end: 1,
                markdown: "XX".into(),
            },
            Splice {
                start: 5,
                end: 6,
                markdown: "Y".into(),
            },
        ],
    };
    commit(&mut engine, context, vec![operation]).unwrap();
    assert_eq!(engine.document(doc).unwrap().markdown, "XXbcdeY\n");
    let context = engine.open_context().unwrap();
    let revision = engine.document(doc).unwrap().source_revision;
    let overlap = Operation::SpliceSource {
        document_id: doc,
        expected_document_source: revision,
        allow_document_restructure: true,
        splices: vec![
            Splice {
                start: 0,
                end: 3,
                markdown: "A".into(),
            },
            Splice {
                start: 2,
                end: 4,
                markdown: "B".into(),
            },
        ],
    };
    assert_eq!(
        commit(&mut engine, context, vec![overlap])
            .unwrap_err()
            .kind,
        ErrorKind::InvalidRange
    );
}

#[test]
fn utf8_and_crlf_split_splices_fail_without_mutation() {
    for range in [1..2, 3..4] {
        let mut engine = engine();
        let doc = engine.import("notes.md", "é\r\n").unwrap();
        let context = engine.open_context().unwrap();
        let revision = engine.document(doc).unwrap().source_revision;
        let op = Operation::SpliceSource {
            document_id: doc,
            expected_document_source: revision,
            allow_document_restructure: true,
            splices: vec![Splice {
                start: range.start,
                end: range.end,
                markdown: "X".into(),
            }],
        };
        assert_eq!(
            commit(&mut engine, context, vec![op]).unwrap_err().kind,
            ErrorKind::InvalidRange
        );
        assert_eq!(engine.document(doc).unwrap().markdown, "é\r\n");
    }
}

#[test]
fn create_rename_and_delete_require_catalog_and_path_versions() {
    let mut engine = engine();
    let context = engine.open_context().unwrap();
    let catalog = engine.catalog_revision();
    let created = commit(
        &mut engine,
        context,
        vec![Operation::CreateDocument {
            path: "new.md".into(),
            expected_catalog: catalog,
            dialect: Dialect::CommonMark,
            markdown: "New.\n".into(),
        }],
    )
    .unwrap();
    let doc = created.created_documents[0];
    let view = engine.document(doc).unwrap();
    let context = engine.open_context().unwrap();
    let catalog = engine.catalog_revision();
    commit(
        &mut engine,
        context,
        vec![Operation::RenameDocument {
            document_id: doc,
            expected_path: view.path_revision,
            expected_catalog: catalog,
            new_path: "renamed.md".into(),
        }],
    )
    .unwrap();
    let view = engine.document(doc).unwrap();
    assert_eq!(view.path, "renamed.md");
    let context = engine.open_context().unwrap();
    let catalog = engine.catalog_revision();
    commit(
        &mut engine,
        context,
        vec![Operation::DeleteDocument {
            document_id: doc,
            expected_source: view.source_revision,
            expected_path: view.path_revision,
            expected_catalog: catalog,
        }],
    )
    .unwrap();
    assert_eq!(
        engine.document(doc).unwrap_err().kind,
        ErrorKind::TargetDeleted
    );
}

#[test]
fn section_insert_replace_move_and_delete_preserve_source_and_ids() {
    let mut engine = engine();
    let doc = engine
        .import("notes.md", "# A\n\nAlpha.\n\n# B\n\nBeta.\n")
        .unwrap();
    let view = engine.document(doc).unwrap();
    let a = view.sections[0].clone();
    let b = view.sections[1].clone();
    let beta = paragraph(&engine, doc, "Beta");
    let context = engine.open_context().unwrap();
    commit(
        &mut engine,
        context,
        vec![Operation::MoveSection {
            document_id: doc,
            section_id: b.id,
            expected_content: b.content_revision,
            expected_placement: b.placement_revision,
            expected_membership: view.membership_revision,
            parent_section_id: None,
            before_section_id: Some(a.id),
        }],
    )
    .unwrap();
    let moved = engine.document(doc).unwrap();
    assert_eq!(moved.sections[0].id, b.id);
    assert_eq!(paragraph(&engine, doc, "Beta").id, beta.id);
    assert_eq!(moved.markdown, "# B\n\nBeta.\n# A\n\nAlpha.\n\n");
    let context = engine.open_context().unwrap();
    let revision = moved.membership_revision;
    commit(
        &mut engine,
        context,
        vec![Operation::InsertSection {
            document_id: doc,
            expected_membership: revision,
            parent_section_id: None,
            before_section_id: None,
            markdown: "# C\n\nGamma.\n".into(),
        }],
    )
    .unwrap();
    let c = engine.document(doc).unwrap().sections[2].clone();
    let context = engine.open_context().unwrap();
    commit(
        &mut engine,
        context,
        vec![Operation::ReplaceSection {
            document_id: doc,
            section_id: c.id,
            expected_content: c.content_revision,
            expected_heading_level: 1,
            markdown: "# C changed\n\nDelta.\n".into(),
        }],
    )
    .unwrap();
    assert_eq!(engine.document(doc).unwrap().sections[2].id, c.id);
    let c = engine.document(doc).unwrap().sections[2].clone();
    let context = engine.open_context().unwrap();
    commit(
        &mut engine,
        context,
        vec![Operation::DeleteSection {
            document_id: doc,
            section_id: c.id,
            expected_content: c.content_revision,
            expected_placement: c.placement_revision,
        }],
    )
    .unwrap();
    assert!(!engine.document(doc).unwrap().markdown.contains("Delta"));
}

#[test]
fn split_block_tombstones_old_handle_instead_of_retargeting() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "One paragraph.\n").unwrap();
    let old = paragraph(&engine, doc, "One");
    let context = engine.open_context().unwrap();
    let revision = engine.document(doc).unwrap().source_revision;
    commit(
        &mut engine,
        context,
        vec![Operation::SpliceSource {
            document_id: doc,
            expected_document_source: revision,
            allow_document_restructure: true,
            splices: vec![Splice {
                start: 0,
                end: old.range.end,
                markdown: "First.\n\nSecond.\n".into(),
            }],
        }],
    )
    .unwrap();
    let context = engine.open_context().unwrap();
    assert_eq!(
        engine
            .read_block(context, doc, old.id, true)
            .unwrap_err()
            .kind,
        ErrorKind::TargetDeleted
    );
    assert_eq!(
        engine
            .document(doc)
            .unwrap()
            .blocks
            .iter()
            .filter(|b| b.kind == BlockKind::Paragraph)
            .count(),
        2
    );
}

#[test]
fn duplicate_text_ids_are_distinct_and_unrelated_shift_preserves_them() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "Same.\n\nSame.\n").unwrap();
    let view = engine.document(doc).unwrap();
    let paragraphs: Vec<_> = view
        .blocks
        .iter()
        .filter(|b| b.kind == BlockKind::Paragraph)
        .cloned()
        .collect();
    assert_ne!(paragraphs[0].id, paragraphs[1].id);
    let context = engine.open_context().unwrap();
    commit(
        &mut engine,
        context,
        vec![replace(doc, &paragraphs[0], "Different and longer.\n")],
    )
    .unwrap();
    assert!(
        engine
            .document(doc)
            .unwrap()
            .blocks
            .iter()
            .any(|b| b.id == paragraphs[1].id && b.markdown == "Same.")
    );
}

#[test]
fn semantic_reads_track_reference_definition_changes() {
    let mut engine = engine();
    let doc = engine
        .import("notes.md", "See [x].\n\n[x]: /old\n\nTarget.\n")
        .unwrap();
    let reader = engine.open_context().unwrap();
    let writer = engine.open_context().unwrap();
    let source = paragraph(&engine, doc, "See");
    let target = paragraph(&engine, doc, "Target");
    engine.read_block(reader, doc, source.id, false).unwrap();
    let proposal = engine
        .propose(request(
            reader,
            vec![replace(doc, &target, "Changed target.\n")],
        ))
        .unwrap();
    let old = engine.document(doc).unwrap();
    let start = old.markdown.find("/old").unwrap();
    commit(
        &mut engine,
        writer,
        vec![Operation::SpliceSource {
            document_id: doc,
            expected_document_source: old.source_revision,
            allow_document_restructure: true,
            splices: vec![Splice {
                start,
                end: start + 4,
                markdown: "/new".into(),
            }],
        }],
    )
    .unwrap();
    assert_eq!(
        engine
            .commit(proposal.id, &proposal.commit_ticket)
            .unwrap_err()
            .kind,
        ErrorKind::StaleRead
    );
}

#[test]
fn additional_preconditions_cannot_erase_an_observed_read() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "Old.\n").unwrap();
    let context = engine.open_context().unwrap();
    let block = paragraph(&engine, doc, "Old");
    engine.read_block(context, doc, block.id, true).unwrap();
    let mut proposal = request(context, vec![replace(doc, &block, "New.\n")]);
    proposal.additional_preconditions.push(Precondition {
        kind: DependencyKind::BlockSource,
        target_id: block.id.to_string(),
        revision: engine.catalog_revision(),
    });
    // catalog revision happens to equal the original revision here; force a different valid epoch sequence.
    proposal.additional_preconditions[0].revision =
        smd_types::Revision::new(engine.epoch, 0).unwrap();
    assert_eq!(
        engine.propose(proposal).unwrap_err().kind,
        ErrorKind::StaleRead
    );
}

struct ManualClock(Arc<AtomicU64>);
impl Clock for ManualClock {
    fn now_millis(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}
#[test]
fn expired_context_fails_but_frozen_proposal_can_commit() {
    let clock = Arc::new(AtomicU64::new(100));
    let mut engine = ReferenceEngine::with_sources(
        ReferenceConfig::default(),
        Box::new(ManualClock(Arc::clone(&clock))),
        Box::new(DeterministicIds::new(4)),
    )
    .unwrap();
    let doc = engine.import("notes.md", "Old.\n").unwrap();
    let context = engine.open_context().unwrap();
    let block = paragraph(&engine, doc, "Old");
    let proposal = engine
        .propose(request(context, vec![replace(doc, &block, "New.\n")]))
        .unwrap();
    clock.store(100_000, Ordering::Relaxed);
    assert_eq!(
        engine.read_document(context, doc).unwrap_err().kind,
        ErrorKind::ContextExpired
    );
    engine.commit(proposal.id, &proposal.commit_ticket).unwrap();
}

#[test]
fn wire_schema_examples_deserialize_and_unknown_fields_fail() {
    let example = include_str!("../../../spec/examples/proposal.json");
    let _: ProposalRequest = serde_json::from_str(example).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(example).unwrap();
    value["operations"][0]["typo"] = serde_json::json!(true);
    assert!(serde_json::from_value::<ProposalRequest>(value).is_err());
}

#[test]
fn optional_request_fields_are_absent_not_null_on_wire() {
    let input = include_str!("../../../spec/examples/proposal.json");
    let proposal: ProposalRequest = serde_json::from_str(input).unwrap();
    let encoded = serde_json::to_value(&proposal).unwrap();
    assert!(encoded.get("parent_proposal_id").is_none());
    assert!(encoded.get("proposal_ticket").is_none());
    for key in ["parent_proposal_id", "proposal_ticket"] {
        let mut invalid = encoded.clone();
        invalid[key] = serde_json::Value::Null;
        assert!(serde_json::from_value::<ProposalRequest>(invalid).is_err());
    }
    let _: ProposalRequest = serde_json::from_value(encoded).unwrap();
}

#[test]
fn merging_paragraphs_retires_both_handles_without_guessing_a_successor() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "A.\n\nB.\n").unwrap();
    let first = paragraph(&engine, doc, "A.");
    let second = paragraph(&engine, doc, "B.");
    let context = engine.open_context().unwrap();
    let revision = engine.document(doc).unwrap().source_revision;
    commit(
        &mut engine,
        context,
        vec![Operation::SpliceSource {
            document_id: doc,
            expected_document_source: revision,
            allow_document_restructure: true,
            splices: vec![Splice {
                start: 2,
                end: 4,
                markdown: " ".into(),
            }],
        }],
    )
    .unwrap();
    assert_eq!(engine.document(doc).unwrap().markdown, "A. B.\n");
    let context = engine.open_context().unwrap();
    for id in [first.id, second.id] {
        assert_eq!(
            engine.read_block(context, doc, id, true).unwrap_err().kind,
            ErrorKind::TargetDeleted
        );
    }
    let merged = paragraph(&engine, doc, "A. B.");
    assert_ne!(merged.id, first.id);
    assert_ne!(merged.id, second.id);
}

#[test]
fn outline_body_reads_reject_changed_premises() {
    let mut engine = engine();
    let requirements = engine
        .import("requirements.md", "# Timeout\n\nWait 30 seconds.\n")
        .unwrap();
    let runbook = engine.import("runbook.md", "Instructions.\n").unwrap();
    let reader = engine.open_context().unwrap();
    let writer = engine.open_context().unwrap();
    let outline = engine.outline(reader, requirements).unwrap();
    assert!(outline[0].markdown.contains("30 seconds"));
    let target = paragraph(&engine, runbook, "Instructions");
    let proposal = engine
        .propose(request(
            reader,
            vec![replace(runbook, &target, "Wait 30 seconds.")],
        ))
        .unwrap();
    let premise = paragraph(&engine, requirements, "Wait");
    commit(
        &mut engine,
        writer,
        vec![replace(requirements, &premise, "Wait 5 seconds.")],
    )
    .unwrap();
    assert_eq!(
        engine
            .commit(proposal.id, &proposal.commit_ticket)
            .unwrap_err()
            .kind,
        ErrorKind::StaleRead
    );
}

#[test]
fn section_insert_rejects_wrong_parent_and_sibling_absorption() {
    for source in ["# A\n\nAlpha.\n", "# A\n\n### B\n\nBody.\n"] {
        let mut engine = engine();
        let doc = engine.import("notes.md", source).unwrap();
        let view = engine.document(doc).unwrap();
        let context = engine.open_context().unwrap();
        let (parent, before, revision) = if view.sections.len() == 1 {
            (None, None, view.membership_revision)
        } else {
            (
                Some(view.sections[0].id),
                Some(view.sections[1].id),
                view.sections[0].membership_revision,
            )
        };
        let result = commit(
            &mut engine,
            context,
            vec![Operation::InsertSection {
                document_id: doc,
                expected_membership: revision,
                parent_section_id: parent,
                before_section_id: before,
                markdown: "## New\n\nNew body.\n".into(),
            }],
        );
        assert_eq!(result.unwrap_err().kind, ErrorKind::StructureChanged);
        assert_eq!(engine.document(doc).unwrap().markdown, source);
    }
}

#[test]
fn adjacent_trivia_cannot_be_smuggled_into_replace_block() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "Old.\n\nOther.\n").unwrap();
    let block = paragraph(&engine, doc, "Old");
    let context = engine.open_context().unwrap();
    let operation = Operation::ReplaceBlock {
        document_id: doc,
        block_id: block.id,
        expected_source: block.source_revision,
        expected_kind: "paragraph".into(),
        markdown: "New.\n\n".into(),
    };
    assert_eq!(
        commit(&mut engine, context, vec![operation])
            .unwrap_err()
            .kind,
        ErrorKind::StructureChanged
    );
    assert_eq!(engine.document(doc).unwrap().markdown, "Old.\n\nOther.\n");
}

#[test]
fn nullable_section_destination_keys_must_be_present() {
    let mut engine = engine();
    let doc = engine.import("notes.md", "# A\n").unwrap();
    let view = engine.document(doc).unwrap();
    let insert = Operation::InsertSection {
        document_id: doc,
        expected_membership: view.membership_revision,
        parent_section_id: None,
        before_section_id: None,
        markdown: "# B\n".into(),
    };
    let section = &view.sections[0];
    let moved = Operation::MoveSection {
        document_id: doc,
        section_id: section.id,
        expected_content: section.content_revision,
        expected_placement: section.placement_revision,
        expected_membership: view.membership_revision,
        parent_section_id: None,
        before_section_id: None,
    };
    for operation in [insert, moved] {
        let value = serde_json::to_value(&operation).unwrap();
        assert!(serde_json::from_value::<Operation>(value.clone()).is_ok());
        for key in ["parent_section_id", "before_section_id"] {
            let mut missing = value.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<Operation>(missing).is_err());
        }
    }
}

#[test]
fn move_no_op_cannot_hide_a_reparent_request() {
    let mut engine = engine();
    let source = "# A\n\n## B\n\nBody.\n";
    let doc = engine.import("notes.md", source).unwrap();
    let view = engine.document(doc).unwrap();
    let section = &view.sections[1];
    let context = engine.open_context().unwrap();
    let result = commit(
        &mut engine,
        context,
        vec![Operation::MoveSection {
            document_id: doc,
            section_id: section.id,
            expected_content: section.content_revision,
            expected_placement: section.placement_revision,
            expected_membership: view.membership_revision,
            parent_section_id: None,
            before_section_id: None,
        }],
    );
    assert_eq!(result.unwrap_err().kind, ErrorKind::StructureChanged);
    assert_eq!(engine.document(doc).unwrap().markdown, source);
}

#[test]
fn proposal_quota_bounds_reference_retention() {
    let config = ReferenceConfig {
        max_proposals: 1,
        ..ReferenceConfig::default()
    };
    let mut engine = ReferenceEngine::with_sources(
        config,
        Box::new(FixedClock),
        Box::new(DeterministicIds::new(0)),
    )
    .unwrap();
    let doc = engine.import("notes.md", "Old.\n").unwrap();
    let block = paragraph(&engine, doc, "Old");
    let context = engine.open_context().unwrap();
    engine
        .propose(request(context, vec![replace(doc, &block, "New.")]))
        .unwrap();
    assert_eq!(
        engine
            .propose(request(context, vec![replace(doc, &block, "Other.")]))
            .unwrap_err()
            .kind,
        ErrorKind::ResourceExhausted
    );
}

#[test]
fn context_capacity_recovers_after_explicit_close() {
    let config = ReferenceConfig {
        max_contexts: 1,
        ..ReferenceConfig::default()
    };
    let mut engine = ReferenceEngine::with_sources(
        config,
        Box::new(FixedClock),
        Box::new(DeterministicIds::new(0)),
    )
    .unwrap();
    let context = engine.open_context().unwrap();
    assert_eq!(
        engine.open_context().unwrap_err().kind,
        ErrorKind::ResourceExhausted
    );
    engine.close_context(context);
    assert!(engine.open_context().is_ok());
}

#[test]
fn failed_read_admission_does_not_leave_partial_dependencies() {
    let config = ReferenceConfig {
        max_dependencies: 1,
        ..ReferenceConfig::default()
    };
    let mut engine = ReferenceEngine::with_sources(
        config,
        Box::new(FixedClock),
        Box::new(DeterministicIds::new(0)),
    )
    .unwrap();
    let premise = engine.import("premise.md", "Old premise.\n").unwrap();
    let target = engine.import("target.md", "Target.\n").unwrap();
    let reader = engine.open_context().unwrap();
    let writer = engine.open_context().unwrap();
    let premise_block = paragraph(&engine, premise, "Old");
    let target_block = paragraph(&engine, target, "Target");
    assert_eq!(
        engine
            .read_block(reader, premise, premise_block.id, true)
            .unwrap_err()
            .kind,
        ErrorKind::ResourceExhausted
    );
    commit(
        &mut engine,
        writer,
        vec![replace(premise, &premise_block, "New premise.")],
    )
    .unwrap();
    commit(
        &mut engine,
        reader,
        vec![replace(target, &target_block, "Updated target.")],
    )
    .unwrap();
}

#[test]
fn oversized_proposal_fails_before_retention_or_mutation() {
    let config = ReferenceConfig {
        max_changed_bytes: 3,
        max_proposals: 1,
        ..ReferenceConfig::default()
    };
    let mut engine = ReferenceEngine::with_sources(
        config,
        Box::new(FixedClock),
        Box::new(DeterministicIds::new(0)),
    )
    .unwrap();
    let doc = engine.import("notes.md", "Old.\n").unwrap();
    let block = paragraph(&engine, doc, "Old");
    let context = engine.open_context().unwrap();
    let before = engine.sequence();
    assert_eq!(
        engine
            .propose(request(context, vec![replace(doc, &block, "Too long.")]))
            .unwrap_err()
            .kind,
        ErrorKind::ResourceExhausted
    );
    assert!(
        engine
            .propose(request(context, vec![replace(doc, &block, "New")]))
            .is_ok()
    );
    assert_eq!(engine.sequence(), before);
    assert_eq!(engine.document(doc).unwrap().markdown, "Old.\n");
}

#[test]
fn proposal_read_set_is_frozen_at_creation() {
    let mut engine = engine();
    let premise = engine.import("premise.md", "Old premise.\n").unwrap();
    let target = engine.import("target.md", "Target.\n").unwrap();
    let reader = engine.open_context().unwrap();
    let writer = engine.open_context().unwrap();
    let premise_block = paragraph(&engine, premise, "Old");
    let target_block = paragraph(&engine, target, "Target");
    let proposal = engine
        .propose(request(
            reader,
            vec![replace(target, &target_block, "Updated target.")],
        ))
        .unwrap();
    engine
        .read_block(reader, premise, premise_block.id, true)
        .unwrap();
    commit(
        &mut engine,
        writer,
        vec![replace(premise, &premise_block, "New premise.")],
    )
    .unwrap();
    engine.commit(proposal.id, &proposal.commit_ticket).unwrap();
}

#[test]
fn document_membership_covers_nested_sections_but_not_bodies() {
    let mut engine = engine();
    let doc = engine
        .import("notes.md", "# A\n\nAlpha.\n\n# B\n\nBeta.\n")
        .unwrap();
    let before = engine.document(doc).unwrap();
    let alpha = paragraph(&engine, doc, "Alpha");
    let context = engine.open_context().unwrap();
    commit(
        &mut engine,
        context,
        vec![replace(doc, &alpha, "Alpha two.")],
    )
    .unwrap();
    let edited = engine.document(doc).unwrap();
    assert_eq!(edited.membership_revision, before.membership_revision);

    let context = engine.open_context().unwrap();
    commit(
        &mut engine,
        context,
        vec![Operation::InsertSection {
            document_id: doc,
            expected_membership: edited.sections[1].membership_revision,
            parent_section_id: Some(edited.sections[1].id),
            before_section_id: None,
            markdown: "## Nested\n\nNew.\n".into(),
        }],
    )
    .unwrap();
    let nested = engine.document(doc).unwrap();
    assert_eq!(nested.sections.len(), 3);
    assert_ne!(nested.membership_revision, edited.membership_revision);
}
