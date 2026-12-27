//! Lock-free mutation preparation outside the single commit writer (STORAGE.md §7, W05).
//!
//! Resolves all 9 SMD v0.1 mutation shapes against an immutable `WorkspaceSnapshot`,
//! checks write preconditions and frozen read dependencies, transforms W03 `SourceBuffer`s,
//! parses candidate documents, checks structural postconditions, and computes deterministic
//! re-identification and tombstones without acquiring the durable writer lock.

use crate::IdSource;
use crate::operation::{DependencyKind, Operation};
use crate::scope::{DependencyKey, ScopeHandle, ScopeSelector};
use crate::snapshot::{
    DocumentEntry, LoadedDocument, SnapshotCatalog, TombstoneInfo, WorkspaceSnapshot,
    block_kind_str,
};
use smd_markdown::{BlockKind, ParsedDocument};
use smd_store::{
    ByteRange, ByteSplice, CHECKPOINT_FORMAT_VERSION, CheckpointBlockEntry,
    DocumentCheckpointPayload, DocumentVersionRecord, DurableStore, IdentityDelta,
    IdentityDeltaAction, IdentityRecord,
};
use smd_text::{SourceBuffer, Splice as TextSplice};
use smd_types::{
    BlockId, Dialect, DocumentId, ErrorKind, Limits, RelativePath, Result, Revision, Sequence,
    SmdError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

#[derive(Clone, Debug)]
struct PlannedEdit {
    range: Range<usize>,
    text: String,
}

#[derive(Clone, Debug)]
struct SectionShape {
    at: usize,
    bytes: usize,
    level: u8,
    parent: Option<BlockId>,
    old_id: Option<BlockId>,
}

#[derive(Default)]
struct DocEditPlan {
    edits: Vec<PlannedEdit>,
    replace_targets: BTreeSet<BlockId>,
    moves: Vec<(Range<usize>, usize)>,
    allow_restructure: bool,
    expected_sections: Vec<SectionShape>,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedBlock {
    pub id: BlockId,
    pub kind: BlockKind,
    pub range: Range<usize>,
    pub is_new: bool,
    pub source_changed: bool,
    pub placement_changed: bool,
    /// For an outline heading: its section's text, level, parent or children changed.
    pub section_changed: bool,
    pub old_source_rev: Option<Revision>,
    pub old_placement_rev: Option<Revision>,
    pub old_section_rev: Option<Revision>,
    pub old_created_seq: Option<Sequence>,
}

#[derive(Clone, Debug)]
pub(crate) struct PreparedDocumentChange {
    pub document_id: DocumentId,
    pub is_create: bool,
    pub is_delete: bool,
    pub path: RelativePath,
    pub path_key: String,
    pub path_changed: bool,
    pub source_changed: bool,
    pub references_changed: bool,
    pub membership_changed: bool,
    pub dialect: Dialect,
    pub old_source_rev: Option<Revision>,
    pub old_path_rev: Option<Revision>,
    pub old_references_rev: Option<Revision>,
    pub old_membership_rev: Option<Revision>,
    pub new_source: SourceBuffer,
    pub new_parsed: ParsedDocument,
    pub splices: Vec<ByteSplice>,
    pub blocks: Vec<PreparedBlock>,
    pub tombstoned: Vec<(BlockId, String, Sequence, Revision, Revision, Revision)>,
}

/// Complete candidate mutation prepared outside the commit writer lock.
pub(crate) struct PreparedMutation {
    pub prepared_at_sequence: Sequence,
    pub catalog_mutating: bool,
    pub prepared_catalog_revision: Revision,
    /// Exact `(source_revision, path_revision)` of every existing touched document at prep time.
    pub touched_doc_versions: BTreeMap<DocumentId, (Revision, Revision)>,
    /// Mandatory write preconditions collected from all operations (for final revalidation).
    pub write_preconditions: Vec<(DependencyKey, Revision)>,
    /// Destination paths claimed by creates/renames (for final revalidation).
    pub claimed_path_keys: BTreeMap<String, Option<DocumentId>>,
    pub document_changes: Vec<PreparedDocumentChange>,
    pub is_no_op: bool,
}

/// Finalized document state stamped with the assigned commit sequence.
pub(crate) struct FinalizedDocument {
    pub entry: DocumentEntry,
    pub version_record: DocumentVersionRecord,
    pub identity_records: Vec<IdentityRecord>,
    pub identity_deltas: Vec<IdentityDelta>,
    pub tombstones: Vec<TombstoneInfo>,
    pub checkpoint_payload: Option<DocumentCheckpointPayload>,
    pub splices: Vec<ByteSplice>,
    pub generated_ids: Vec<BlockId>,
}

/// Resolve the current revision for any `DependencyKey` against an immutable `WorkspaceSnapshot`.
pub(crate) fn revision_for(
    catalog: &SnapshotCatalog,
    store: &dyn DurableStore,
    snapshot: &WorkspaceSnapshot,
    key: &DependencyKey,
) -> Result<Option<Revision>> {
    use DependencyKind as D;
    if key.kind == D::WorkspaceCatalog {
        return Ok((key.target_id == snapshot.workspace_id.to_string())
            .then_some(snapshot.catalog_revision));
    }

    // Handle engine-issued `scope_<hex>` handles via SnapshotCatalog's scope registry.
    if matches!(key.kind, D::ScopeMembership | D::ScopeContent)
        && let Ok(handle) = key.target_id.parse::<ScopeHandle>()
    {
        let Some(selector) = catalog.resolve_scope(&handle) else {
            return Ok(None);
        };
        return match selector {
            ScopeSelector::Workspace => Ok(Some(if key.kind == D::ScopeMembership {
                snapshot.catalog_revision
            } else {
                snapshot.workspace_content_revision
            })),
            ScopeSelector::Document { document_id } => {
                let Some(entry) = snapshot.document_entry(document_id) else {
                    return Ok(None);
                };
                Ok(Some(if key.kind == D::ScopeMembership {
                    entry.membership_revision
                } else {
                    entry.source_revision
                }))
            }
            ScopeSelector::Section {
                document_id,
                section_id,
            } => {
                if snapshot.document_entry(document_id).is_none() {
                    return Ok(None);
                }
                let doc = catalog.load_document(store, snapshot, document_id)?;
                let Some(sec) = doc.sections.get(&section_id) else {
                    return Ok(None);
                };
                Ok(Some(if key.kind == D::ScopeMembership {
                    sec.membership_revision
                } else {
                    sec.content_revision
                }))
            }
            ScopeSelector::PathPrefix { prefix } => {
                if key.kind == D::ScopeMembership {
                    return Ok(Some(snapshot.catalog_revision));
                }
                let prefix_str = prefix.as_str();
                let mut max_rev = snapshot.catalog_revision;
                for (_, entry) in snapshot.documents.iter() {
                    let p = entry.path.as_str();
                    if (p == prefix_str
                        || p.strip_prefix(prefix_str)
                            .is_some_and(|rest| rest.starts_with('/')))
                        && entry.source_revision > max_rev
                    {
                        max_rev = entry.source_revision;
                    }
                }
                Ok(Some(max_rev))
            }
        };
    }

    if let Ok(doc_id) = key.target_id.parse::<DocumentId>() {
        let Some(entry) = snapshot.document_entry(doc_id) else {
            return Ok(None);
        };
        return Ok(match key.kind {
            D::DocumentSource | D::ScopeContent => Some(entry.source_revision),
            D::DocumentPath => Some(entry.path_revision),
            D::DocumentReferences => Some(entry.references_revision),
            D::ScopeMembership => Some(entry.membership_revision),
            _ => None,
        });
    }

    if let Ok(block_id) = key.target_id.parse::<BlockId>() {
        if snapshot.is_tombstoned(block_id) {
            return Ok(None);
        }
        // Locate the document owning `block_id` lazily via `identity_current` or loaded docs.
        if let Ok(Some(id_rec)) = store.get_identity_current(block_id)
            && snapshot.document_entry(id_rec.document_id).is_some()
        {
            let doc = catalog.load_document(store, snapshot, id_rec.document_id)?;
            if let Some(meta) = doc.blocks.get(&block_id) {
                return Ok(match key.kind {
                    D::BlockSource => Some(meta.source_revision),
                    D::BlockPlacement => Some(meta.placement_revision),
                    D::SectionContent | D::ScopeContent => {
                        doc.sections.get(&block_id).map(|s| s.content_revision)
                    }
                    D::ScopeMembership => {
                        doc.sections.get(&block_id).map(|s| s.membership_revision)
                    }
                    _ => None,
                });
            }
        }
        // Fallback scan over snapshot documents (covers newly prepared/resident docs).
        for (doc_id, _) in snapshot.documents.iter() {
            let doc = catalog.load_document(store, snapshot, *doc_id)?;
            if let Some(meta) = doc.blocks.get(&block_id) {
                return Ok(match key.kind {
                    D::BlockSource => Some(meta.source_revision),
                    D::BlockPlacement => Some(meta.placement_revision),
                    D::SectionContent | D::ScopeContent => {
                        doc.sections.get(&block_id).map(|s| s.content_revision)
                    }
                    D::ScopeMembership => {
                        doc.sections.get(&block_id).map(|s| s.membership_revision)
                    }
                    _ => None,
                });
            }
        }
    }

    Ok(None)
}

/// Validate write preconditions and frozen read dependencies against `current`.
pub(crate) fn revalidate_predicates(
    catalog: &SnapshotCatalog,
    store: &dyn DurableStore,
    current: &WorkspaceSnapshot,
    write_preconditions: &[(DependencyKey, Revision)],
    frozen_reads: &[(DependencyKey, Revision)],
    claimed_path_keys: &BTreeMap<String, Option<DocumentId>>,
) -> Result<()> {
    for (key, expected) in write_preconditions {
        if revision_for(catalog, store, current, key)? != Some(*expected) {
            return Err(SmdError::new(
                ErrorKind::WriteConflict,
                format!(
                    "write precondition changed: {:?} {}",
                    key.kind, key.target_id
                ),
            ));
        }
    }
    for (path_key, except_doc) in claimed_path_keys {
        if let Some(existing) = current.resolve_path_key(path_key)
            && Some(existing) != *except_doc
        {
            return Err(SmdError::new(
                ErrorKind::WriteConflict,
                format!("destination path already exists: {path_key}"),
            ));
        }
    }
    for (key, expected) in frozen_reads {
        if revision_for(catalog, store, current, key)? != Some(*expected) {
            return Err(SmdError::new(
                ErrorKind::StaleRead,
                format!(
                    "observed dependency changed: {:?} {}",
                    key.kind, key.target_id
                ),
            ));
        }
    }
    Ok(())
}

/// Prepare a full multi-operation mutation against an immutable `prep_snapshot`
/// WITHOUT acquiring the single commit writer lock.
#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_mutation(
    catalog: &SnapshotCatalog,
    store: &dyn DurableStore,
    limits: &Limits,
    base_snapshot: &WorkspaceSnapshot,
    prep_snapshot: &WorkspaceSnapshot,
    operations: &[Operation],
    frozen_reads: &[(DependencyKey, Revision)],
    ids: &mut dyn IdSource,
) -> Result<PreparedMutation> {
    use DependencyKind as D;

    let mut edit_plans: BTreeMap<DocumentId, DocEditPlan> = BTreeMap::new();
    let mut creates: Vec<(RelativePath, String, String)> = Vec::new();
    let mut renames: BTreeMap<DocumentId, (RelativePath, String)> = BTreeMap::new();
    let mut deletes: BTreeSet<DocumentId> = BTreeSet::new();
    let mut write_preconditions: Vec<(DependencyKey, Revision)> = Vec::new();
    let mut touched_doc_versions: BTreeMap<DocumentId, (Revision, Revision)> = BTreeMap::new();
    let mut claimed_path_keys: BTreeMap<String, Option<DocumentId>> = BTreeMap::new();
    let mut catalog_mutating = false;

    let mut check_write = |kind: D, target: String, expected: Revision| -> Result<()> {
        let key = DependencyKey::new(kind, target);
        if revision_for(catalog, store, base_snapshot, &key)? != Some(expected)
            || revision_for(catalog, store, prep_snapshot, &key)? != Some(expected)
        {
            return Err(SmdError::new(
                ErrorKind::WriteConflict,
                format!(
                    "write precondition changed: {:?} {}",
                    key.kind, key.target_id
                ),
            ));
        }
        write_preconditions.push((key, expected));
        Ok(())
    };

    for op in operations {
        if let Some(doc_id) = op.document_id() {
            if base_snapshot.document_entry(doc_id).is_none() {
                return Err(SmdError::new(
                    ErrorKind::TargetDeleted,
                    "document is absent or deleted in base snapshot",
                ));
            }
            let entry = prep_snapshot.document_entry(doc_id).ok_or_else(|| {
                SmdError::new(
                    ErrorKind::TargetDeleted,
                    "document is absent or deleted in current snapshot",
                )
            })?;
            touched_doc_versions
                .entry(doc_id)
                .or_insert((entry.source_revision, entry.path_revision));
        }

        match op {
            Operation::CreateDocument {
                path,
                expected_catalog,
                dialect,
                markdown,
            } => {
                if *dialect != Dialect::CommonMark {
                    return Err(SmdError::new(
                        ErrorKind::UnsupportedOperation,
                        "only commonmark-0.31.2 dialect is enabled in v0.1",
                    ));
                }
                check_write(
                    D::WorkspaceCatalog,
                    prep_snapshot.workspace_id.to_string(),
                    *expected_catalog,
                )?;
                let rel = RelativePath::new(path.clone())?;
                let path_key = rel.as_str().to_lowercase();
                if prep_snapshot.resolve_path_key(&path_key).is_some()
                    || claimed_path_keys.contains_key(&path_key)
                {
                    return Err(SmdError::new(
                        ErrorKind::WriteConflict,
                        "destination path already exists",
                    ));
                }
                if markdown.len() > limits.document_bytes {
                    return Err(SmdError::new(
                        ErrorKind::ResourceExhausted,
                        "document size limit exceeded",
                    ));
                }
                claimed_path_keys.insert(path_key.clone(), None);
                creates.push((rel, path_key, markdown.clone()));
                catalog_mutating = true;
            }
            Operation::RenameDocument {
                document_id,
                expected_path,
                expected_catalog,
                new_path,
            } => {
                check_write(D::DocumentPath, document_id.to_string(), *expected_path)?;
                check_write(
                    D::WorkspaceCatalog,
                    prep_snapshot.workspace_id.to_string(),
                    *expected_catalog,
                )?;
                let rel = RelativePath::new(new_path.clone())?;
                let path_key = rel.as_str().to_lowercase();
                if let Some(existing) = prep_snapshot.resolve_path_key(&path_key)
                    && existing != *document_id
                {
                    return Err(SmdError::new(
                        ErrorKind::WriteConflict,
                        "destination path already exists",
                    ));
                }
                if claimed_path_keys.contains_key(&path_key) {
                    return Err(SmdError::new(
                        ErrorKind::WriteConflict,
                        "duplicate destination path in transaction",
                    ));
                }
                if renames
                    .insert(*document_id, (rel, path_key.clone()))
                    .is_some()
                {
                    return Err(SmdError::new(
                        ErrorKind::InvalidRequest,
                        "multiple renames of one document",
                    ));
                }
                claimed_path_keys.insert(path_key, Some(*document_id));
                catalog_mutating = true;
            }
            Operation::DeleteDocument {
                document_id,
                expected_source,
                expected_path,
                expected_catalog,
            } => {
                check_write(D::DocumentSource, document_id.to_string(), *expected_source)?;
                check_write(D::DocumentPath, document_id.to_string(), *expected_path)?;
                check_write(
                    D::WorkspaceCatalog,
                    prep_snapshot.workspace_id.to_string(),
                    *expected_catalog,
                )?;
                if !deletes.insert(*document_id) {
                    return Err(SmdError::new(
                        ErrorKind::InvalidRequest,
                        "duplicate document deletion",
                    ));
                }
                catalog_mutating = true;
            }
            Operation::ReplaceBlock {
                document_id,
                block_id,
                expected_source,
                expected_kind,
                markdown,
            } => {
                check_write(D::BlockSource, block_id.to_string(), *expected_source)?;
                let doc = catalog.load_document(store, prep_snapshot, *document_id)?;
                let meta = doc.blocks.get(block_id).ok_or_else(|| {
                    SmdError::new(ErrorKind::TargetDeleted, "block is absent or tombstoned")
                })?;
                let block = &doc.parsed.blocks()[meta.local_index];
                if block_kind_str(block.kind) != expected_kind
                    || block.kind == BlockKind::Document
                    || block.kind == BlockKind::Trivia
                {
                    return Err(SmdError::new(
                        ErrorKind::StructureChanged,
                        "expected block kind does not match",
                    ));
                }
                let replacement = parse_md(markdown)?;
                let top: Vec<_> = replacement
                    .blocks()
                    .iter()
                    .filter(|node| node.parent == Some(0) && node.kind != BlockKind::Trivia)
                    .collect();
                if top.len() != 1
                    || top[0].kind != block.kind
                    || top[0].range.start != 0
                    || top[0].range.end != markdown.len()
                {
                    return Err(SmdError::new(
                        ErrorKind::StructureChanged,
                        "replacement must be exactly one block of the same kind without adjacent trivia",
                    ));
                }
                let plan = edit_plans.entry(*document_id).or_default();
                plan.edits.push(PlannedEdit {
                    range: block.range.clone(),
                    text: markdown.clone(),
                });
                plan.replace_targets.insert(*block_id);
            }
            Operation::ReplaceSection {
                document_id,
                section_id,
                expected_content,
                expected_heading_level,
                markdown,
            } => {
                check_write(D::SectionContent, section_id.to_string(), *expected_content)?;
                let doc = catalog.load_document(store, prep_snapshot, *document_id)?;
                let sec = doc.sections.get(section_id).ok_or_else(|| {
                    SmdError::new(ErrorKind::TargetDeleted, "section is absent or tombstoned")
                })?;
                check_section_level(markdown, *expected_heading_level)?;
                let plan = edit_plans.entry(*document_id).or_default();
                plan.edits.push(PlannedEdit {
                    range: sec.range.clone(),
                    text: markdown.clone(),
                });
                plan.expected_sections.push(SectionShape {
                    at: sec.range.start,
                    bytes: markdown.len(),
                    level: *expected_heading_level,
                    parent: sec.parent_heading_id,
                    old_id: Some(*section_id),
                });
            }
            Operation::SpliceSource {
                document_id,
                expected_document_source,
                allow_document_restructure,
                splices,
            } => {
                check_write(
                    D::DocumentSource,
                    document_id.to_string(),
                    *expected_document_source,
                )?;
                if splices.is_empty() || splices.len() > limits.operations_per_transaction {
                    return Err(SmdError::new(
                        ErrorKind::ResourceExhausted,
                        "source splice count out of bounds",
                    ));
                }
                let doc = catalog.load_document(store, prep_snapshot, *document_id)?;
                let plan = edit_plans.entry(*document_id).or_default();
                plan.allow_restructure |= *allow_document_restructure;
                for s in splices {
                    doc.source
                        .validate_range(&(s.start..s.end))
                        .map_err(|e| SmdError::new(ErrorKind::InvalidRange, e.to_string()))?;
                    plan.edits.push(PlannedEdit {
                        range: s.start..s.end,
                        text: s.markdown.clone(),
                    });
                }
            }
            Operation::InsertSection {
                document_id,
                expected_membership,
                parent_section_id,
                before_section_id,
                markdown,
            } => {
                let target =
                    parent_section_id.map_or_else(|| document_id.to_string(), |id| id.to_string());
                check_write(D::ScopeMembership, target, *expected_membership)?;
                let doc = catalog.load_document(store, prep_snapshot, *document_id)?;
                let at = loaded_insertion_point(&doc, *parent_section_id, *before_section_id)?;
                let level = parse_single_section_level(markdown)?;
                check_loaded_destination(&doc, *parent_section_id, level)?;
                let plan = edit_plans.entry(*document_id).or_default();
                plan.edits.push(PlannedEdit {
                    range: at..at,
                    text: markdown.clone(),
                });
                plan.expected_sections.push(SectionShape {
                    at,
                    bytes: markdown.len(),
                    level,
                    parent: *parent_section_id,
                    old_id: None,
                });
            }
            Operation::DeleteSection {
                document_id,
                section_id,
                expected_content,
                expected_placement,
            } => {
                check_write(D::SectionContent, section_id.to_string(), *expected_content)?;
                check_write(
                    D::BlockPlacement,
                    section_id.to_string(),
                    *expected_placement,
                )?;
                let doc = catalog.load_document(store, prep_snapshot, *document_id)?;
                let sec = doc.sections.get(section_id).ok_or_else(|| {
                    SmdError::new(ErrorKind::TargetDeleted, "section is absent or tombstoned")
                })?;
                edit_plans
                    .entry(*document_id)
                    .or_default()
                    .edits
                    .push(PlannedEdit {
                        range: sec.range.clone(),
                        text: String::new(),
                    });
            }
            Operation::MoveSection {
                document_id,
                section_id,
                expected_content,
                expected_placement,
                expected_membership,
                parent_section_id,
                before_section_id,
            } => {
                check_write(D::SectionContent, section_id.to_string(), *expected_content)?;
                check_write(
                    D::BlockPlacement,
                    section_id.to_string(),
                    *expected_placement,
                )?;
                let target =
                    parent_section_id.map_or_else(|| document_id.to_string(), |id| id.to_string());
                check_write(D::ScopeMembership, target, *expected_membership)?;
                let doc = catalog.load_document(store, prep_snapshot, *document_id)?;
                let sec = doc.sections.get(section_id).ok_or_else(|| {
                    SmdError::new(ErrorKind::TargetDeleted, "section is absent or tombstoned")
                })?;
                let at = loaded_insertion_point(&doc, *parent_section_id, *before_section_id)?;
                check_loaded_destination(&doc, *parent_section_id, sec.level)?;
                if at >= sec.range.start && at < sec.range.end {
                    return Err(SmdError::new(
                        ErrorKind::StructureChanged,
                        "cannot move section into itself or descendants",
                    ));
                }
                if at == sec.range.end {
                    if sec.parent_heading_id == *parent_section_id {
                        continue;
                    }
                    return Err(SmdError::new(
                        ErrorKind::StructureChanged,
                        "unchanged source position cannot implement the requested section reparenting",
                    ));
                }
                let section_bytes = doc.read_range(sec.range.clone())?;
                let plan = edit_plans.entry(*document_id).or_default();
                plan.edits.push(PlannedEdit {
                    range: sec.range.clone(),
                    text: String::new(),
                });
                plan.edits.push(PlannedEdit {
                    range: at..at,
                    text: section_bytes,
                });
                plan.moves.push((sec.range.clone(), at));
                plan.expected_sections.push(SectionShape {
                    at,
                    bytes: sec.range.len(),
                    level: sec.level,
                    parent: *parent_section_id,
                    old_id: Some(*section_id),
                });
            }
        }
    }

    // Reject overlapping operations on the same document (delete vs edit/rename, rename vs edit).
    for id in &deletes {
        if edit_plans.contains_key(id) || renames.contains_key(id) {
            return Err(SmdError::new(
                ErrorKind::InvalidRequest,
                "document deletion overlaps another operation",
            ));
        }
    }
    if edit_plans.keys().any(|id| renames.contains_key(id)) {
        return Err(SmdError::new(
            ErrorKind::InvalidRequest,
            "simultaneous rename and source edits in one transaction are not permitted",
        ));
    }

    // Validate all frozen read dependencies against `prep_snapshot`.
    for (key, expected) in frozen_reads {
        if revision_for(catalog, store, prep_snapshot, key)? != Some(*expected) {
            return Err(SmdError::new(
                ErrorKind::StaleRead,
                format!(
                    "observed dependency changed: {:?} {}",
                    key.kind, key.target_id
                ),
            ));
        }
    }

    let mut document_changes = Vec::new();

    // Prepare source edits using W03 SourceBuffer::apply + full parse + postconditions.
    for (doc_id, mut plan) in edit_plans {
        let entry = prep_snapshot.document_entry(doc_id).ok_or_else(|| {
            SmdError::new(ErrorKind::TargetDeleted, "document missing during prepare")
        })?;
        let old = catalog.load_document(store, prep_snapshot, doc_id)?;
        normalize_planned_edits(&mut plan.edits, &old.source)?;

        let text_splices: Vec<TextSplice> = plan
            .edits
            .iter()
            .map(|e| TextSplice {
                range: e.range.clone(),
                insert: e.text.clone(),
            })
            .collect();
        let new_source = old
            .source
            .apply(&text_splices)
            .map_err(|e| SmdError::new(ErrorKind::InvalidRange, e.to_string()))?;
        if new_source.len() > limits.document_bytes {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "document size limit exceeded",
            ));
        }
        let flat_new = new_source
            .try_to_source(limits.document_bytes)
            .map_err(|e| SmdError::new(ErrorKind::ResourceExhausted, e.to_string()))?;
        if flat_new == old.parsed.source() {
            continue; // Byte-identical no-op!
        }

        let new_parsed = parse_md(&flat_new)?;
        if !plan.allow_restructure {
            check_unaffected_blocks(&old, &new_parsed, &plan.edits, &plan.moves)?;
        }

        let (prepared_blocks, tombstoned) = reidentify_blocks(&old, &new_parsed, &plan, ids)?;
        for target in &plan.replace_targets {
            if !prepared_blocks.iter().any(|b| b.id == *target) {
                return Err(SmdError::new(
                    ErrorKind::StructureChanged,
                    "replacement no longer identifies the declared block in its surrounding context",
                ));
            }
        }
        let new_block_ids: Vec<BlockId> = prepared_blocks.iter().map(|b| b.id).collect();
        for shape in &plan.expected_sections {
            let start = insertion_after_shift(shape.at, &plan.edits);
            let section = new_parsed
                .sections()
                .iter()
                .find(|s| s.range.start == start && s.level == shape.level)
                .ok_or_else(|| {
                    SmdError::new(
                        ErrorKind::StructureChanged,
                        "section insertion/replacement did not preserve intended outline shape",
                    )
                })?;
            let parent = section.parent.map(|local| new_block_ids[local]);
            if parent != shape.parent || section.range.end != start + shape.bytes {
                return Err(SmdError::new(
                    ErrorKind::StructureChanged,
                    "section has an unintended parent or absorbs source outside its declared region",
                ));
            }
        }
        if !plan.allow_restructure {
            for before in old.parsed.sections() {
                let id = old.block_order[before.heading];
                let explicitly_affected = plan.edits.iter().any(|edit| {
                    edit.range.start <= before.range.start && edit.range.end > before.range.start
                }) || plan
                    .expected_sections
                    .iter()
                    .any(|shape| shape.old_id == Some(id));
                if !explicitly_affected {
                    let after = new_parsed
                        .sections()
                        .iter()
                        .find(|section| new_block_ids[section.heading] == id)
                        .ok_or_else(|| {
                            SmdError::new(
                                ErrorKind::StructureChanged,
                                "untouched outline heading disappeared",
                            )
                        })?;
                    if before.parent.map(|l| old.block_order[l])
                        != after.parent.map(|l| new_block_ids[l])
                    {
                        return Err(SmdError::new(
                            ErrorKind::StructureChanged,
                            "edit changed the parent of an untouched outline section",
                        ));
                    }
                }
            }
        }

        let references_changed =
            reference_signature(&old.parsed) != reference_signature(&new_parsed);
        let membership_changed = document_membership(&old.parsed, &old.block_order)
            != document_membership(&new_parsed, &new_block_ids);

        let byte_splices = plan
            .edits
            .into_iter()
            .map(|e| ByteSplice {
                start: e.range.start,
                end: e.range.end,
                insert: e.text,
            })
            .collect();

        document_changes.push(PreparedDocumentChange {
            document_id: doc_id,
            is_create: false,
            is_delete: false,
            path: entry.path.clone(),
            path_key: entry.path_key.clone(),
            path_changed: false,
            source_changed: true,
            references_changed,
            membership_changed,
            dialect: entry.dialect,
            old_source_rev: Some(entry.source_revision),
            old_path_rev: Some(entry.path_revision),
            old_references_rev: Some(entry.references_revision),
            old_membership_rev: Some(entry.membership_revision),
            new_source,
            new_parsed,
            splices: byte_splices,
            blocks: prepared_blocks,
            tombstoned,
        });
    }

    // Prepare renames.
    for (doc_id, (new_path, new_path_key)) in renames {
        let entry = prep_snapshot
            .document_entry(doc_id)
            .ok_or_else(|| SmdError::new(ErrorKind::TargetDeleted, "rename target missing"))?;
        if entry.path == new_path {
            continue; // No-op rename.
        }
        let old = catalog.load_document(store, prep_snapshot, doc_id)?;
        let blocks = old
            .block_order
            .iter()
            .map(|bid| {
                let m = old.blocks.get(bid).unwrap();
                let pb = &old.parsed.blocks()[m.local_index];
                PreparedBlock {
                    id: *bid,
                    kind: m.kind,
                    range: pb.range.clone(),
                    is_new: false,
                    source_changed: false,
                    placement_changed: false,
                    section_changed: false,
                    old_source_rev: Some(m.source_revision),
                    old_placement_rev: Some(m.placement_revision),
                    old_section_rev: Some(m.section_revision),
                    old_created_seq: Some(Sequence::new(m.source_revision.sequence()).unwrap()),
                }
            })
            .collect();
        document_changes.push(PreparedDocumentChange {
            document_id: doc_id,
            is_create: false,
            is_delete: false,
            path: new_path,
            path_key: new_path_key,
            path_changed: true,
            source_changed: false,
            references_changed: false,
            membership_changed: false,
            dialect: entry.dialect,
            old_source_rev: Some(entry.source_revision),
            old_path_rev: Some(entry.path_revision),
            old_references_rev: Some(entry.references_revision),
            old_membership_rev: Some(entry.membership_revision),
            new_source: old.source.clone(),
            new_parsed: old.parsed.clone(),
            splices: vec![],
            blocks,
            tombstoned: vec![],
        });
    }

    // Prepare deletes.
    for doc_id in deletes {
        let entry = prep_snapshot
            .document_entry(doc_id)
            .ok_or_else(|| SmdError::new(ErrorKind::TargetDeleted, "delete target missing"))?;
        let old = catalog.load_document(store, prep_snapshot, doc_id)?;
        let tombstoned = old
            .block_order
            .iter()
            .map(|bid| {
                let m = old.blocks.get(bid).unwrap();
                (
                    *bid,
                    block_kind_str(m.kind).to_string(),
                    Sequence::new(m.source_revision.sequence().max(1)).unwrap(),
                    m.source_revision,
                    m.placement_revision,
                    m.section_revision,
                )
            })
            .collect();
        document_changes.push(PreparedDocumentChange {
            document_id: doc_id,
            is_create: false,
            is_delete: true,
            path: entry.path.clone(),
            path_key: entry.path_key.clone(),
            path_changed: false,
            source_changed: false,
            references_changed: false,
            membership_changed: false,
            dialect: entry.dialect,
            old_source_rev: Some(entry.source_revision),
            old_path_rev: Some(entry.path_revision),
            old_references_rev: Some(entry.references_revision),
            old_membership_rev: Some(entry.membership_revision),
            new_source: old.source.clone(),
            new_parsed: old.parsed.clone(),
            splices: vec![],
            blocks: vec![],
            tombstoned,
        });
    }

    // Prepare creates.
    for (path, path_key, markdown) in creates {
        let doc_id = DocumentId::from_uuid(ids.next_uuid())?;
        let new_source = SourceBuffer::new(markdown.as_str());
        let new_parsed = parse_md(&markdown)?;
        let mut blocks = Vec::with_capacity(new_parsed.blocks().len());
        for pb in new_parsed.blocks() {
            blocks.push(PreparedBlock {
                id: BlockId::from_uuid(ids.next_uuid())?,
                kind: pb.kind,
                range: pb.range.clone(),
                is_new: true,
                source_changed: true,
                placement_changed: true,
                section_changed: true,
                old_source_rev: None,
                old_placement_rev: None,
                old_section_rev: None,
                old_created_seq: None,
            });
        }
        document_changes.push(PreparedDocumentChange {
            document_id: doc_id,
            is_create: true,
            is_delete: false,
            path,
            path_key,
            path_changed: true,
            source_changed: true,
            references_changed: true,
            membership_changed: true,
            dialect: Dialect::CommonMark,
            old_source_rev: None,
            old_path_rev: None,
            old_references_rev: None,
            old_membership_rev: None,
            new_source,
            new_parsed,
            splices: vec![],
            blocks,
            tombstoned: vec![],
        });
    }

    let is_no_op = document_changes.is_empty();
    Ok(PreparedMutation {
        prepared_at_sequence: prep_snapshot.sequence,
        catalog_mutating,
        prepared_catalog_revision: prep_snapshot.catalog_revision,
        touched_doc_versions,
        write_preconditions,
        claimed_path_keys,
        document_changes,
        is_no_op,
    })
}

/// Stamp a `PreparedDocumentChange` with the newly assigned commit `sequence`/`revision`,
/// producing the resident `DocumentEntry`, `DocumentVersionRecord`, identity rows/deltas,
/// and optional checkpoint payload ready for atomic SQLite persistence.
pub(crate) fn finalize_document_change(
    change: PreparedDocumentChange,
    sequence: Sequence,
    revision: Revision,
    write_checkpoint: bool,
) -> Result<FinalizedDocument> {
    let source_root = change.new_source.object_root();
    let source_rev = if change.source_changed || change.is_create {
        revision
    } else {
        change.old_source_rev.unwrap_or(revision)
    };
    let path_rev = if change.path_changed || change.is_create {
        revision
    } else {
        change.old_path_rev.unwrap_or(revision)
    };
    let references_rev = if change.references_changed || change.is_create {
        revision
    } else {
        change.old_references_rev.unwrap_or(revision)
    };
    let membership_rev = if change.membership_changed || change.is_create {
        revision
    } else {
        change.old_membership_rev.unwrap_or(revision)
    };

    let mut identity_records = Vec::new();
    let mut identity_deltas = Vec::new();
    let mut generated_ids = Vec::new();
    let mut block_entries = Vec::with_capacity(change.blocks.len());
    let mut chk_blocks = Vec::with_capacity(change.blocks.len());

    for b in &change.blocks {
        let b_src_rev = if b.is_new || b.source_changed {
            revision
        } else {
            b.old_source_rev.unwrap_or(revision)
        };
        let b_place_rev = if b.is_new || b.placement_changed {
            revision
        } else {
            b.old_placement_rev.unwrap_or(revision)
        };
        let b_sec_rev = if b.is_new || b.source_changed || b.section_changed {
            revision
        } else {
            b.old_section_rev.unwrap_or(revision)
        };

        let created_seq = b.old_created_seq.unwrap_or(sequence);
        let kind_str = block_kind_str(b.kind).to_string();

        if b.is_new {
            generated_ids.push(b.id);
        }
        if b.is_new || b.source_changed || b.placement_changed || b_sec_rev == revision {
            identity_records.push(IdentityRecord {
                object_id: b.id,
                document_id: change.document_id,
                live: true,
                kind: kind_str.clone(),
                created_sequence: created_seq,
                deleted_sequence: None,
                source_revision: Sequence::new(b_src_rev.sequence())?,
                placement_revision: Sequence::new(b_place_rev.sequence())?,
                section_revision: Sequence::new(b_sec_rev.sequence())?,
            });
            identity_deltas.push(IdentityDelta {
                sequence,
                object_id: b.id,
                document_id: change.document_id,
                action: if b.is_new {
                    IdentityDeltaAction::Created
                } else if b.placement_changed && !b.source_changed {
                    IdentityDeltaAction::Moved
                } else {
                    IdentityDeltaAction::Updated
                },
                kind: kind_str.clone(),
                live: true,
                source_revision: Sequence::new(b_src_rev.sequence())?,
                placement_revision: Sequence::new(b_place_rev.sequence())?,
                section_revision: Sequence::new(b_sec_rev.sequence())?,
                predecessors: vec![],
                successors: vec![],
                new_range: Some(ByteRange {
                    start: b.range.start,
                    end: b.range.end,
                }),
            });
        }

        block_entries.push((b.id, b_src_rev, b_place_rev, b_sec_rev));
        chk_blocks.push(CheckpointBlockEntry {
            block_id: b.id,
            kind: kind_str,
            start: b.range.start,
            end: b.range.end,
            live: true,
            source_revision: Sequence::new(b_src_rev.sequence())?,
            placement_revision: Sequence::new(b_place_rev.sequence())?,
            section_revision: Sequence::new(b_sec_rev.sequence())?,
        });
    }

    let mut tombstones = Vec::with_capacity(change.tombstoned.len());
    for (bid, kind, created_seq, old_src, old_place, old_sec) in change.tombstoned {
        tombstones.push(TombstoneInfo {
            object_id: bid,
            document_id: change.document_id,
            kind: kind.clone(),
            deleted_sequence: sequence,
        });
        identity_records.push(IdentityRecord {
            object_id: bid,
            document_id: change.document_id,
            live: false,
            kind: kind.clone(),
            created_sequence: created_seq,
            deleted_sequence: Some(sequence),
            source_revision: Sequence::new(old_src.sequence())?,
            placement_revision: Sequence::new(old_place.sequence())?,
            section_revision: Sequence::new(old_sec.sequence())?,
        });
        identity_deltas.push(IdentityDelta {
            sequence,
            object_id: bid,
            document_id: change.document_id,
            action: IdentityDeltaAction::Tombstoned,
            kind,
            live: false,
            source_revision: Sequence::new(old_src.sequence())?,
            placement_revision: Sequence::new(old_place.sequence())?,
            section_revision: Sequence::new(old_sec.sequence())?,
            predecessors: vec![],
            successors: vec![],
            new_range: None,
        });
    }

    let version_record = DocumentVersionRecord {
        document_id: change.document_id,
        sequence,
        path: change.path.clone(),
        path_key: change.path_key.clone(),
        deleted: change.is_delete,
        dialect: change.dialect,
        source_root,
        block_checkpoint_id: None,
        source_revision: Sequence::new(source_rev.sequence())?,
        path_revision: Sequence::new(path_rev.sequence())?,
        references_revision: Sequence::new(references_rev.sequence())?,
    };

    let checkpoint_payload = if write_checkpoint && !change.is_delete {
        Some(DocumentCheckpointPayload {
            format_version: CHECKPOINT_FORMAT_VERSION,
            document_id: change.document_id,
            sequence,
            source_root,
            parser_version: smd_markdown::DIALECT.to_string(),
            blocks: chk_blocks,
        })
    } else {
        None
    };

    let mut entry = DocumentEntry::new_unloaded(
        change.document_id,
        sequence,
        change.path,
        change.path_key,
        change.dialect,
        source_root,
        source_rev,
        path_rev,
        references_rev,
        membership_rev,
    );
    if !change.is_delete {
        let loaded = Arc::new(LoadedDocument::build(
            change.document_id,
            sequence,
            change.new_source,
            change.new_parsed,
            block_entries,
        )?);
        entry = entry.with_loaded(loaded);
    }

    Ok(FinalizedDocument {
        entry,
        version_record,
        identity_records,
        identity_deltas,
        tombstones,
        checkpoint_payload,
        splices: change.splices,
        generated_ids,
    })
}

fn parse_md(source: &str) -> Result<ParsedDocument> {
    ParsedDocument::parse(Arc::<str>::from(source))
        .map_err(|e| SmdError::new(ErrorKind::StructureChanged, e.to_string()))
}

fn normalize_planned_edits(edits: &mut [PlannedEdit], source: &SourceBuffer) -> Result<()> {
    edits.sort_by_key(|e| (e.range.start, e.range.end));
    for e in edits.iter() {
        source
            .validate_range(&e.range)
            .map_err(|err| SmdError::new(ErrorKind::InvalidRange, err.to_string()))?;
    }
    for pair in edits.windows(2) {
        if pair[1].range.start < pair[0].range.end || pair[1].range.start == pair[0].range.start {
            return Err(SmdError::new(
                ErrorKind::InvalidRange,
                "transaction source regions overlap",
            ));
        }
    }
    Ok(())
}

fn shifted(position: usize, delta: i128) -> Option<usize> {
    usize::try_from(position as i128 + delta).ok()
}

fn insertion_after_shift(position: usize, edits: &[PlannedEdit]) -> usize {
    let delta: i128 = edits
        .iter()
        .filter(|e| e.range.start < position && e.range.end <= position)
        .map(|e| e.text.len() as i128 - e.range.len() as i128)
        .sum();
    shifted(position, delta).unwrap_or(position)
}

fn mapped_range(
    range: &Range<usize>,
    edits: &[PlannedEdit],
    moves: &[(Range<usize>, usize)],
    explicit: bool,
) -> Option<Range<usize>> {
    for (moved, destination) in moves {
        if range.start >= moved.start && range.end <= moved.end {
            let start = insertion_after_shift(*destination, edits);
            return Some(start + range.start - moved.start..start + range.end - moved.start);
        }
    }
    if let Some(edit) = edits
        .iter()
        .find(|e| e.range == *range && !e.range.is_empty())
    {
        if explicit {
            let start = insertion_after_shift(range.start, edits);
            return Some(start..start + edit.text.len());
        }
        return None;
    }
    if edits.iter().any(|edit| {
        !edit.range.is_empty()
            && ((edit.range.start < range.start && edit.range.end > range.start)
                || (edit.range.start < range.end && edit.range.end > range.end))
    }) {
        return None;
    }
    let start_delta: i128 = edits
        .iter()
        .filter(|edit| edit.range.end <= range.start)
        .map(|edit| edit.text.len() as i128 - edit.range.len() as i128)
        .sum();
    let end_delta: i128 = edits
        .iter()
        .filter(|edit| {
            edit.range.end < range.end || (!edit.range.is_empty() && edit.range.end == range.end)
        })
        .map(|edit| edit.text.len() as i128 - edit.range.len() as i128)
        .sum();
    let start = shifted(range.start, start_delta)?;
    let end = shifted(range.end, end_delta)?;
    (start <= end).then_some(start..end)
}

fn check_unaffected_blocks(
    old: &LoadedDocument,
    parsed: &ParsedDocument,
    edits: &[PlannedEdit],
    moves: &[(Range<usize>, usize)],
) -> Result<()> {
    for block in old
        .parsed
        .blocks()
        .iter()
        .filter(|n| n.kind != BlockKind::Document)
    {
        let affected = edits.iter().any(|edit| {
            if edit.range.is_empty() {
                edit.range.start > block.range.start && edit.range.start < block.range.end
            } else {
                edit.range.start < block.range.end && edit.range.end > block.range.start
            }
        });
        if !affected
            && let Some(range) = mapped_range(&block.range, edits, moves, false)
            && !parsed
                .blocks()
                .iter()
                .any(|node| node.range == range && node.kind == block.kind)
        {
            return Err(SmdError::new(
                ErrorKind::StructureChanged,
                "edit changed interpretation of an untouched block",
            ));
        }
    }
    Ok(())
}

type TombstoneTuple = (BlockId, String, Sequence, Revision, Revision, Revision);

fn reidentify_blocks(
    old: &LoadedDocument,
    parsed: &ParsedDocument,
    plan: &DocEditPlan,
    ids: &mut dyn IdSource,
) -> Result<(Vec<PreparedBlock>, Vec<TombstoneTuple>)> {
    let mut blocks = Vec::with_capacity(parsed.blocks().len());
    let mut used = BTreeSet::new();

    for node in parsed.blocks() {
        let explicit_section = plan.expected_sections.iter().find(|shape| {
            shape.old_id.is_some()
                && insertion_after_shift(shape.at, &plan.edits) == node.range.start
                && node.kind == BlockKind::Heading
        });
        let matched = old
            .parsed
            .blocks()
            .iter()
            .enumerate()
            .find(|(index, before)| {
                if used.contains(index) || before.kind != node.kind {
                    return false;
                }
                let old_id = old.block_order[*index];
                if explicit_section.and_then(|s| s.old_id) == Some(old_id) {
                    return true;
                }
                if before.kind == BlockKind::Document && node.kind == BlockKind::Document {
                    return true;
                }
                mapped_range(
                    &before.range,
                    &plan.edits,
                    &plan.moves,
                    plan.replace_targets.contains(&old_id),
                ) == Some(node.range.clone())
            });

        if let Some((old_idx, before)) = matched {
            used.insert(old_idx);
            let old_id = old.block_order[old_idx];
            let meta = old.blocks.get(&old_id).unwrap();
            let same_bytes =
                old.parsed.source()[before.range.clone()] == parsed.source()[node.range.clone()];
            blocks.push(PreparedBlock {
                id: old_id,
                kind: node.kind,
                range: node.range.clone(),
                is_new: false,
                source_changed: !same_bytes,
                placement_changed: false,
                section_changed: false,
                old_source_rev: Some(meta.source_revision),
                old_placement_rev: Some(meta.placement_revision),
                old_section_rev: Some(meta.section_revision),
                old_created_seq: Some(Sequence::new(meta.source_revision.sequence().max(1))?),
            });
        } else {
            blocks.push(PreparedBlock {
                id: BlockId::from_uuid(ids.next_uuid())?,
                kind: node.kind,
                range: node.range.clone(),
                is_new: true,
                source_changed: true,
                placement_changed: true,
                section_changed: true,
                old_source_rev: None,
                old_placement_rev: None,
                old_section_rev: None,
                old_created_seq: None,
            });
        }
    }

    let mut tombstoned = Vec::new();
    for (index, &old_id) in old.block_order.iter().enumerate() {
        if !used.contains(&index) {
            let meta = old.blocks.get(&old_id).unwrap();
            tombstoned.push((
                old_id,
                block_kind_str(meta.kind).to_string(),
                Sequence::new(meta.source_revision.sequence().max(1))?,
                meta.source_revision,
                meta.placement_revision,
                meta.section_revision,
            ));
        }
    }

    let new_ids: Vec<BlockId> = blocks.iter().map(|b| b.id).collect();
    for (idx, block) in blocks.iter_mut().enumerate() {
        if !block.is_new
            && let Some(old_meta) = old.blocks.get(&block.id)
            && placement_signature(parsed, &new_ids, idx)
                != placement_signature(&old.parsed, &old.block_order, old_meta.local_index)
        {
            block.placement_changed = true;
        }
    }

    // Compare each section with its own previous text rather than intersecting changed blocks:
    // enclosing blocks, the document root above all, overlap every section. The stored
    // revision also guards the section's membership, so its direct children count as well.
    for section in parsed.sections() {
        let id = new_ids[section.heading];
        let unchanged = old.sections.get(&id).is_some_and(|before| {
            old.parsed.source()[before.range.clone()] == parsed.source()[section.range.clone()]
                && before.level == section.level
                && before.parent_heading_id == section.parent.map(|local| new_ids[local])
                && outline_membership(&old.parsed, &old.block_order, id)
                    == outline_membership(parsed, &new_ids, id)
        });
        blocks[section.heading].section_changed = !unchanged;
    }

    Ok((blocks, tombstoned))
}

fn reference_signature(parsed: &ParsedDocument) -> Vec<(String, String, Option<String>)> {
    parsed
        .references()
        .iter()
        .map(|r| (r.label.clone(), r.destination.clone(), r.title.clone()))
        .collect()
}

/// Every section in order with its parent and level. An outline read returns nested sections and
/// filters them by level, so all three decide which sections belong to the document's outline.
fn document_membership(
    parsed: &ParsedDocument,
    ids: &[BlockId],
) -> Vec<(BlockId, Option<BlockId>, u8)> {
    parsed
        .sections()
        .iter()
        .map(|section| {
            (
                ids[section.heading],
                section.parent.map(|local| ids[local]),
                section.level,
            )
        })
        .collect()
}

/// Direct child sections of `parent`, in order.
fn outline_membership(parsed: &ParsedDocument, ids: &[BlockId], parent: BlockId) -> Vec<BlockId> {
    parsed
        .sections()
        .iter()
        .filter(|s| s.parent.map(|l| ids[l]) == Some(parent))
        .map(|s| ids[s.heading])
        .collect()
}

fn placement_signature(
    parsed: &ParsedDocument,
    ids: &[BlockId],
    index: usize,
) -> (
    Option<BlockId>,
    Option<BlockId>,
    Option<BlockId>,
    String,
    String,
) {
    let block = &parsed.blocks()[index];
    let siblings: Vec<_> = parsed
        .blocks()
        .iter()
        .filter(|other| other.parent == block.parent && other.id != index)
        .collect();
    let previous = siblings
        .iter()
        .filter(|other| other.range.end <= block.range.start)
        .max_by_key(|other| other.range.end);
    let next = siblings
        .iter()
        .filter(|other| other.range.start >= block.range.end)
        .min_by_key(|other| other.range.start);
    let left = previous.map_or(block.range.start, |node| node.range.end);
    let right = next.map_or(block.range.end, |node| node.range.start);
    (
        block.parent.map(|id| ids[id]),
        previous.map(|node| ids[node.id]),
        next.map(|node| ids[node.id]),
        parsed.source()[left..block.range.start].to_owned(),
        parsed.source()[block.range.end..right].to_owned(),
    )
}

fn parse_single_section_level(source: &str) -> Result<u8> {
    let parsed = parse_md(source)?;
    let roots: Vec<_> = parsed
        .sections()
        .iter()
        .filter(|s| s.parent.is_none())
        .collect();
    if roots.len() != 1 || roots[0].range.start != 0 || roots[0].range.end != source.len() {
        return Err(SmdError::new(
            ErrorKind::StructureChanged,
            "section replacement requires one root heading covering all source",
        ));
    }
    Ok(roots[0].level)
}

fn check_section_level(source: &str, level: u8) -> Result<()> {
    if !(1..=6).contains(&level) || parse_single_section_level(source)? != level {
        return Err(SmdError::new(
            ErrorKind::StructureChanged,
            "unexpected section heading level",
        ));
    }
    Ok(())
}

fn check_loaded_destination(
    doc: &LoadedDocument,
    parent: Option<BlockId>,
    level: u8,
) -> Result<()> {
    if let Some(parent_id) = parent {
        let sec = doc.sections.get(&parent_id).ok_or_else(|| {
            SmdError::new(
                ErrorKind::TargetDeleted,
                "parent section is absent or tombstoned",
            )
        })?;
        if level <= sec.level {
            return Err(SmdError::new(
                ErrorKind::StructureChanged,
                "inserted heading must be deeper than destination parent",
            ));
        }
    }
    Ok(())
}

fn loaded_insertion_point(
    doc: &LoadedDocument,
    parent: Option<BlockId>,
    before: Option<BlockId>,
) -> Result<usize> {
    if let Some(parent_id) = parent
        && doc.sections.get(&parent_id).is_none()
    {
        return Err(SmdError::new(
            ErrorKind::TargetDeleted,
            "parent section is absent or tombstoned",
        ));
    }
    if let Some(before_id) = before {
        let sec = doc.sections.get(&before_id).ok_or_else(|| {
            SmdError::new(
                ErrorKind::TargetDeleted,
                "before section is absent or tombstoned",
            )
        })?;
        if sec.parent_heading_id != parent {
            return Err(SmdError::new(
                ErrorKind::StructureChanged,
                "before section is not a child of destination parent",
            ));
        }
        return Ok(sec.range.start);
    }
    if let Some(parent_id) = parent {
        return Ok(doc.sections.get(&parent_id).unwrap().range.end);
    }
    Ok(doc.source.len())
}
