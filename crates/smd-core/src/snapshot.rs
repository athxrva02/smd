//! Immutable workspace snapshots, lazy document loading, and atomic root publication
//! backed by `ArcSwap<WorkspaceSnapshot>`, W03 persistent maps/trees, and `DurableStore`
//! (STORAGE.md §5).

use crate::scope::{ScopeHandle, ScopeSelector};
use arc_swap::{ArcSwap, ArcSwapOption};
use smd_markdown::{BlockKind, ParsedDocument};
use smd_store::{DurableStore, StoreError};
use smd_text::SourceBuffer;
use smd_text::map::PersistentMap;
use smd_text::objects::ObjectId;
use smd_text::positions::{Gravity, SpanId, SpanIndex, TrackedSpan};
use smd_types::{
    BlockId, Dialect, DocumentId, Epoch, ErrorKind, RelativePath, Result, Revision, Sequence,
    SmdError, Snapshot, WorkspaceId,
};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

fn map_store_error(err: StoreError) -> SmdError {
    SmdError::new(err.error_kind(), err.to_string())
}

pub(crate) fn block_kind_str(kind: BlockKind) -> &'static str {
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

/// Persistent metadata for one live block in a `LoadedDocument`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockMeta {
    pub id: BlockId,
    pub kind: BlockKind,
    pub local_index: usize,
    pub span_id: SpanId,
    pub source_revision: Revision,
    pub placement_revision: Revision,
    pub section_revision: Revision,
}

/// Persistent metadata for one document-level outline section in a `LoadedDocument`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionMeta {
    pub heading_id: BlockId,
    pub parent_heading_id: Option<BlockId>,
    pub level: u8,
    pub title: String,
    pub range: Range<usize>,
    pub content_revision: Revision,
    pub placement_revision: Revision,
    pub membership_revision: Revision,
}

/// Tombstone entry preserved across commits to prevent silent ID retargeting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TombstoneInfo {
    pub object_id: BlockId,
    pub document_id: DocumentId,
    pub kind: String,
    pub deleted_sequence: Sequence,
}

/// Resident immutable document view lazily materialized from durable roots.
#[derive(Debug)]
pub struct LoadedDocument {
    pub document_id: DocumentId,
    pub sequence: Sequence,
    pub source_root: ObjectId,
    pub source: SourceBuffer,
    pub parsed: ParsedDocument,
    pub blocks: PersistentMap<BlockId, BlockMeta>,
    pub block_order: Vec<BlockId>,
    pub spans: SpanIndex,
    pub sections: PersistentMap<BlockId, SectionMeta>,
    pub section_order: Vec<BlockId>,
    pub estimated_bytes: usize,
}

impl LoadedDocument {
    /// Assemble a verified `LoadedDocument` from a `SourceBuffer`, its exact parse,
    /// and a 1:1 block-identity table matching `parsed.blocks()`.
    pub fn build(
        document_id: DocumentId,
        sequence: Sequence,
        source: SourceBuffer,
        parsed: ParsedDocument,
        block_entries: Vec<(BlockId, Revision, Revision, Revision)>,
    ) -> Result<Self> {
        let parsed_blocks = parsed.blocks();
        if parsed_blocks.len() != block_entries.len() {
            return Err(SmdError::new(
                ErrorKind::RecoveryRequired,
                format!(
                    "parsed block count ({}) disagrees with persisted identity count ({})",
                    parsed_blocks.len(),
                    block_entries.len()
                ),
            ));
        }

        let mut blocks = PersistentMap::new();
        let mut block_order = Vec::with_capacity(parsed_blocks.len());
        let mut spans = SpanIndex::new();
        let mut local_to_id = Vec::with_capacity(parsed_blocks.len());

        for (idx, (pb, (block_id, src_rev, place_rev, sec_rev))) in
            parsed_blocks.iter().zip(block_entries).enumerate()
        {
            let span_id = SpanId((idx as u64) + 1);
            spans = spans
                .insert(TrackedSpan {
                    id: span_id,
                    range: pb.range.clone(),
                    start_gravity: Gravity::Right,
                    end_gravity: Gravity::Left,
                })
                .map_err(|e| {
                    SmdError::new(
                        ErrorKind::RecoveryRequired,
                        format!("failed indexing block span for {block_id}: {e}"),
                    )
                })?;
            blocks = blocks.insert(
                block_id,
                BlockMeta {
                    id: block_id,
                    kind: pb.kind,
                    local_index: idx,
                    span_id,
                    source_revision: src_rev,
                    placement_revision: place_rev,
                    section_revision: sec_rev,
                },
            );
            block_order.push(block_id);
            local_to_id.push(block_id);
        }

        let mut sections = PersistentMap::new();
        let mut section_order = Vec::with_capacity(parsed.sections().len());
        for sec in parsed.sections() {
            let heading_id = *local_to_id.get(sec.heading).ok_or_else(|| {
                SmdError::new(
                    ErrorKind::RecoveryRequired,
                    "section heading index out of parsed block bounds",
                )
            })?;
            let parent_heading_id = sec
                .parent
                .map(|p| {
                    local_to_id.get(p).copied().ok_or_else(|| {
                        SmdError::new(
                            ErrorKind::RecoveryRequired,
                            "section parent heading index out of parsed block bounds",
                        )
                    })
                })
                .transpose()?;
            let heading_meta = blocks.get(&heading_id).ok_or_else(|| {
                SmdError::new(
                    ErrorKind::RecoveryRequired,
                    "section heading metadata missing from block map",
                )
            })?;
            sections = sections.insert(
                heading_id,
                SectionMeta {
                    heading_id,
                    parent_heading_id,
                    level: sec.level,
                    title: sec.title.clone(),
                    range: sec.range.clone(),
                    content_revision: heading_meta.section_revision,
                    placement_revision: heading_meta.placement_revision,
                    membership_revision: heading_meta.section_revision,
                },
            );
            section_order.push(heading_id);
        }

        let source_root = source.object_root();
        let retention = SourceBuffer::retained_stats(&[&source]);
        let estimated_bytes = retention
            .source_bytes
            .saturating_add(retention.line_index_bytes)
            .saturating_add(retention.node_payload_bytes)
            .saturating_add(source.len())
            .saturating_add(block_order.len().saturating_mul(128))
            .saturating_add(section_order.len().saturating_mul(128));

        Ok(Self {
            document_id,
            sequence,
            source_root,
            source,
            parsed,
            blocks,
            block_order,
            spans,
            sections,
            section_order,
            estimated_bytes,
        })
    }

    pub fn block_range(&self, id: BlockId) -> Option<Range<usize>> {
        let meta = self.blocks.get(&id)?;
        self.spans.get(meta.span_id).map(|t| t.range)
    }

    pub fn read_block_source(&self, id: BlockId) -> Result<(BlockMeta, Range<usize>, String)> {
        let meta = self
            .blocks
            .get(&id)
            .ok_or_else(|| SmdError::new(ErrorKind::TargetDeleted, "block not found in snapshot"))?
            .clone();
        let range = self
            .spans
            .get(meta.span_id)
            .map(|t| t.range)
            .ok_or_else(|| {
                SmdError::new(
                    ErrorKind::RecoveryRequired,
                    "block span missing from interval index",
                )
            })?;
        let text = self
            .source
            .read(range.clone())
            .map_err(|e| SmdError::new(ErrorKind::InvalidRange, e.to_string()))?
            .into_owned();
        Ok((meta, range, text))
    }

    pub fn read_section_source(&self, id: BlockId) -> Result<(SectionMeta, String)> {
        let meta = self
            .sections
            .get(&id)
            .ok_or_else(|| {
                SmdError::new(ErrorKind::TargetDeleted, "section not found in snapshot")
            })?
            .clone();
        let text = self
            .source
            .read(meta.range.clone())
            .map_err(|e| SmdError::new(ErrorKind::InvalidRange, e.to_string()))?
            .into_owned();
        Ok((meta, text))
    }

    pub fn read_range(&self, range: Range<usize>) -> Result<String> {
        self.source
            .read(range)
            .map(|cow| cow.into_owned())
            .map_err(|e| SmdError::new(ErrorKind::InvalidRange, e.to_string()))
    }
}

/// Immutable catalog entry for one live document at a specific workspace snapshot.
/// Its `loaded` slot is populated lazily on first read and supports lock-free warm hits.
#[derive(Debug)]
pub struct DocumentEntry {
    pub document_id: DocumentId,
    pub version_sequence: Sequence,
    pub path: RelativePath,
    pub path_key: String,
    pub dialect: Dialect,
    pub source_root: ObjectId,
    pub source_revision: Revision,
    pub path_revision: Revision,
    pub references_revision: Revision,
    pub membership_revision: Revision,
    loaded: Arc<ArcSwapOption<LoadedDocument>>,
}

impl DocumentEntry {
    #[allow(clippy::too_many_arguments)]
    pub fn new_unloaded(
        document_id: DocumentId,
        version_sequence: Sequence,
        path: RelativePath,
        path_key: String,
        dialect: Dialect,
        source_root: ObjectId,
        source_revision: Revision,
        path_revision: Revision,
        references_revision: Revision,
        membership_revision: Revision,
    ) -> Self {
        Self {
            document_id,
            version_sequence,
            path,
            path_key,
            dialect,
            source_root,
            source_revision,
            path_revision,
            references_revision,
            membership_revision,
            loaded: Arc::new(ArcSwapOption::empty()),
        }
    }

    pub fn with_loaded(mut self, doc: Arc<LoadedDocument>) -> Self {
        self.loaded = Arc::new(ArcSwapOption::from(Some(doc)));
        self
    }

    /// Lock-free warm check for resident document state.
    pub fn loaded_if_resident(&self) -> Option<Arc<LoadedDocument>> {
        self.loaded.load_full()
    }

    /// Store a freshly materialized immutable `LoadedDocument` in this entry.
    pub(crate) fn cache_loaded(&self, doc: Arc<LoadedDocument>) {
        self.loaded.store(Some(doc));
    }

    /// Evict resident parsed/source buffers without altering snapshot identity.
    pub fn evict_loaded(&self) {
        self.loaded.store(None);
    }
}

/// Immutable, atomically published workspace root (STORAGE.md §5).
#[derive(Debug)]
pub struct WorkspaceSnapshot {
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub sequence: Sequence,
    pub head_root: ObjectId,
    pub catalog_revision: Revision,
    pub workspace_content_revision: Revision,
    pub documents: PersistentMap<DocumentId, DocumentEntry>,
    pub paths: PersistentMap<String, DocumentId>,
    pub tombstones: PersistentMap<BlockId, TombstoneInfo>,
}

impl WorkspaceSnapshot {
    pub fn snapshot_id(&self) -> Snapshot {
        Snapshot {
            epoch: self.epoch,
            sequence: self.sequence,
        }
    }

    pub fn document_entry(&self, id: DocumentId) -> Option<&DocumentEntry> {
        self.documents.get(&id)
    }

    pub fn resolve_path_key(&self, path_key: &str) -> Option<DocumentId> {
        self.paths.get(&path_key.to_string()).copied()
    }

    pub fn is_tombstoned(&self, block_id: BlockId) -> bool {
        self.tombstones.get(&block_id).is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogStats {
    pub warm_hits: usize,
    pub cold_loads: usize,
    pub cached_snapshots: usize,
    pub resident_documents: usize,
}

/// Manages the atomically published current `WorkspaceSnapshot`, bounded historical
/// snapshot resolution from immutable durable roots, and lazy document loading.
pub struct SnapshotCatalog {
    current: ArcSwap<WorkspaceSnapshot>,
    history: RwLock<BTreeMap<Sequence, Arc<WorkspaceSnapshot>>>,
    scopes: RwLock<BTreeMap<ScopeHandle, ScopeSelector>>,
    max_cached_snapshots: usize,
    retention_floor: AtomicU64,
    warm_hits: AtomicUsize,
    cold_loads: AtomicUsize,
}

impl SnapshotCatalog {
    pub const DEFAULT_MAX_CACHED_SNAPSHOTS: usize = 64;

    /// Bootstrap an initial immutable snapshot lazily from a durable store without
    /// loading document source buffers into memory until first read.
    pub fn bootstrap_from_store(store: &dyn DurableStore) -> Result<Self> {
        Self::bootstrap_with_capacity(store, Self::DEFAULT_MAX_CACHED_SNAPSHOTS)
    }

    pub fn bootstrap_with_capacity(
        store: &dyn DurableStore,
        max_cached_snapshots: usize,
    ) -> Result<Self> {
        let header = store.header().map_err(map_store_error)?;
        let epoch_uuid = header.epoch.as_uuid();
        let catalog_revision = Revision::new(epoch_uuid, header.head_sequence.get())?;
        let workspace_content_revision = Revision::new(epoch_uuid, header.head_sequence.get())?;

        let mut documents = PersistentMap::new();
        let mut paths = PersistentMap::new();
        let mut tombstones = PersistentMap::new();

        for dv in store
            .list_documents_current(false)
            .map_err(map_store_error)?
        {
            let entry = DocumentEntry::new_unloaded(
                dv.document_id,
                dv.sequence,
                dv.path,
                dv.path_key.clone(),
                dv.dialect,
                dv.source_root,
                Revision::new(epoch_uuid, dv.source_revision.get())?,
                Revision::new(epoch_uuid, dv.path_revision.get())?,
                Revision::new(epoch_uuid, dv.references_revision.get())?,
                Revision::new(epoch_uuid, dv.sequence.get())?,
            );
            paths = paths.insert(dv.path_key, dv.document_id);
            documents = documents.insert(dv.document_id, entry);

            for id_rec in store
                .list_identities_for_document(dv.document_id, true)
                .map_err(map_store_error)?
            {
                if !id_rec.live {
                    tombstones = tombstones.insert(
                        id_rec.object_id,
                        TombstoneInfo {
                            object_id: id_rec.object_id,
                            document_id: id_rec.document_id,
                            kind: id_rec.kind,
                            deleted_sequence: id_rec
                                .deleted_sequence
                                .unwrap_or(id_rec.created_sequence),
                        },
                    );
                }
            }
        }

        let head = Arc::new(WorkspaceSnapshot {
            workspace_id: header.id,
            epoch: header.epoch,
            sequence: header.head_sequence,
            head_root: header.head_root,
            catalog_revision,
            workspace_content_revision,
            documents,
            paths,
            tombstones,
        });

        let mut history_map = BTreeMap::new();
        history_map.insert(head.sequence, Arc::clone(&head));

        let mut scopes_map = BTreeMap::new();
        scopes_map.insert(
            ScopeHandle::derive(header.id, &ScopeSelector::Workspace),
            ScopeSelector::Workspace,
        );

        Ok(Self {
            current: ArcSwap::from(head),
            history: RwLock::new(history_map),
            scopes: RwLock::new(scopes_map),
            max_cached_snapshots: max_cached_snapshots.max(1),
            retention_floor: AtomicU64::new(header.history_retention_sequence.get()),
            warm_hits: AtomicUsize::new(0),
            cold_loads: AtomicUsize::new(0),
        })
    }

    pub fn register_scope(&self, handle: ScopeHandle, selector: ScopeSelector) {
        self.scopes
            .write()
            .expect("scope registry lock")
            .insert(handle, selector);
    }

    pub fn resolve_scope(&self, handle: &ScopeHandle) -> Option<ScopeSelector> {
        self.scopes
            .read()
            .expect("scope registry lock")
            .get(handle)
            .cloned()
    }

    /// Acquire a strong `Arc` to the latest published snapshot (never holds a short-lived guard).
    pub fn latest(&self) -> Arc<WorkspaceSnapshot> {
        self.current.load_full()
    }

    /// Update the advertised oldest retained snapshot sequence.
    pub fn set_retention_floor(&self, floor: Sequence) {
        self.retention_floor.store(floor.get(), Ordering::Release);
    }

    pub fn retention_floor(&self) -> u64 {
        self.retention_floor.load(Ordering::Acquire)
    }

    /// Atomically publish a new durable `WorkspaceSnapshot` to all new readers.
    pub fn publish(&self, snapshot: Arc<WorkspaceSnapshot>) {
        let seq = snapshot.sequence;
        self.current.store(Arc::clone(&snapshot));
        let mut cache = self.history.write().expect("snapshot history lock");
        cache.insert(seq, snapshot);
        while cache.len() > self.max_cached_snapshots {
            // Keep the newest snapshots; evict oldest cached historical snapshot.
            let Some(&oldest_seq) = cache.keys().next() else {
                break;
            };
            if oldest_seq == seq {
                break;
            }
            cache.remove(&oldest_seq);
        }
    }

    /// Resolve an exact historical or current snapshot without ever reading mutable
    /// `documents_current` rows for an older sequence (STORAGE.md §5).
    pub fn snapshot_at(
        &self,
        store: &dyn DurableStore,
        requested: Snapshot,
    ) -> Result<Arc<WorkspaceSnapshot>> {
        let current = self.latest();
        if requested.epoch != current.epoch {
            return Err(SmdError::new(
                ErrorKind::SnapshotExpired,
                "requested snapshot belongs to another workspace epoch",
            ));
        }
        if requested.sequence == current.sequence {
            return Ok(current);
        }
        if requested.sequence > current.sequence {
            return Err(SmdError::new(
                ErrorKind::SnapshotExpired,
                format!(
                    "requested sequence {} exceeds current head {}",
                    requested.sequence, current.sequence
                ),
            ));
        }
        let floor = self.retention_floor();
        if requested.sequence.get() < floor {
            return Err(SmdError::new(
                ErrorKind::SnapshotExpired,
                format!(
                    "requested sequence {} precedes retention floor {floor}",
                    requested.sequence
                ),
            ));
        }

        if let Some(cached) = self
            .history
            .read()
            .expect("snapshot history lock")
            .get(&requested.sequence)
            .cloned()
        {
            return Ok(cached);
        }

        // Reconstruct immutable snapshot from durable commit/document_versions history.
        let head_root = if requested.sequence == Sequence::ZERO {
            smd_store::empty_workspace_root()
        } else {
            store
                .get_commit(requested.sequence)
                .map_err(map_store_error)?
                .ok_or_else(|| {
                    SmdError::new(
                        ErrorKind::SnapshotExpired,
                        format!("commit at sequence {} not retained", requested.sequence),
                    )
                })?
                .new_workspace_root
        };

        let epoch_uuid = current.epoch.as_uuid();
        let mut documents = PersistentMap::new();
        let mut paths = PersistentMap::new();
        let mut tombstones = PersistentMap::new();

        // Enumerate all known document IDs (including deleted) and resolve each
        // document's immutable version at `requested.sequence` via `document_versions`.
        let all_doc_ids: Vec<DocumentId> = store
            .list_documents_current(true)
            .map_err(map_store_error)?
            .into_iter()
            .map(|d| d.document_id)
            .collect();

        for doc_id in all_doc_ids {
            if let Some(dv) = store
                .get_document_at(doc_id, requested.sequence)
                .map_err(map_store_error)?
                && !dv.deleted
            {
                let entry = DocumentEntry::new_unloaded(
                    dv.document_id,
                    dv.sequence,
                    dv.path,
                    dv.path_key.clone(),
                    dv.dialect,
                    dv.source_root,
                    Revision::new(epoch_uuid, dv.source_revision.get())?,
                    Revision::new(epoch_uuid, dv.path_revision.get())?,
                    Revision::new(epoch_uuid, dv.references_revision.get())?,
                    Revision::new(epoch_uuid, dv.sequence.get())?,
                );
                paths = paths.insert(dv.path_key, dv.document_id);
                documents = documents.insert(dv.document_id, entry);
            }
            for id_rec in store
                .list_identities_for_document(doc_id, true)
                .map_err(map_store_error)?
            {
                if let Some(del_seq) = id_rec.deleted_sequence
                    && del_seq <= requested.sequence
                {
                    tombstones = tombstones.insert(
                        id_rec.object_id,
                        TombstoneInfo {
                            object_id: id_rec.object_id,
                            document_id: id_rec.document_id,
                            kind: id_rec.kind,
                            deleted_sequence: del_seq,
                        },
                    );
                }
            }
        }

        let reconstructed = Arc::new(WorkspaceSnapshot {
            workspace_id: current.workspace_id,
            epoch: current.epoch,
            sequence: requested.sequence,
            head_root,
            catalog_revision: Revision::new(epoch_uuid, requested.sequence.get())?,
            workspace_content_revision: Revision::new(epoch_uuid, requested.sequence.get())?,
            documents,
            paths,
            tombstones,
        });

        let mut cache = self.history.write().expect("snapshot history lock");
        cache.insert(requested.sequence, Arc::clone(&reconstructed));
        while cache.len() > self.max_cached_snapshots {
            let Some(&oldest_seq) = cache.keys().next() else {
                break;
            };
            if oldest_seq == requested.sequence || oldest_seq == current.sequence {
                break;
            }
            cache.remove(&oldest_seq);
        }
        Ok(reconstructed)
    }

    /// Lazily load a document at `snapshot`, returning a lock-free cached `Arc<LoadedDocument>`
    /// on warm hits or loading and verifying immutable objects from `store` on cold misses.
    pub fn load_document(
        &self,
        store: &dyn DurableStore,
        snapshot: &WorkspaceSnapshot,
        document_id: DocumentId,
    ) -> Result<Arc<LoadedDocument>> {
        let entry = snapshot.document_entry(document_id).ok_or_else(|| {
            SmdError::new(ErrorKind::TargetDeleted, "document not found in snapshot")
        })?;

        if let Some(resident) = entry.loaded_if_resident() {
            self.warm_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(resident);
        }

        self.cold_loads.fetch_add(1, Ordering::Relaxed);
        let epoch_uuid = snapshot.epoch.as_uuid();

        // Prefer verified checkpoint + splice/delta replay when a checkpoint exists.
        let loaded = match store.replay_document_identities(
            document_id,
            entry.version_sequence,
            false,
        ) {
            Ok(replayed) => {
                if replayed.source_root != entry.source_root {
                    return Err(SmdError::new(
                        ErrorKind::RecoveryRequired,
                        "replayed source_root disagrees with snapshot document entry",
                    ));
                }
                let flat = replayed
                    .source
                    .try_to_source(smd_markdown::MAX_SOURCE_BYTES)
                    .map_err(|e| SmdError::new(ErrorKind::ResourceExhausted, e.to_string()))?;
                let parsed = ParsedDocument::parse(flat)
                    .map_err(|e| SmdError::new(ErrorKind::RecoveryRequired, e.to_string()))?;

                // Match each parsed block strictly to a live replayed block by (kind, start, end).
                let mut by_span: HashMap<(&str, usize, usize), BlockId> = HashMap::new();
                let mut live_count = 0usize;
                for rb in replayed.blocks.values() {
                    if rb.live {
                        live_count += 1;
                        let r = rb.range.ok_or_else(|| {
                            SmdError::new(
                                ErrorKind::RecoveryRequired,
                                "live replayed block missing span",
                            )
                        })?;
                        if by_span
                            .insert((rb.kind.as_str(), r.start, r.end), rb.block_id)
                            .is_some()
                        {
                            return Err(SmdError::new(
                                ErrorKind::RecoveryRequired,
                                "duplicate (kind, span) in replayed checkpoint state",
                            ));
                        }
                    }
                }
                if live_count != parsed.blocks().len() {
                    return Err(SmdError::new(
                        ErrorKind::RecoveryRequired,
                        format!(
                            "replayed live block count ({live_count}) disagrees with parsed block count ({})",
                            parsed.blocks().len()
                        ),
                    ));
                }

                let mut block_entries = Vec::with_capacity(parsed.blocks().len());
                for pb in parsed.blocks() {
                    let key = (block_kind_str(pb.kind), pb.range.start, pb.range.end);
                    let bid = by_span.remove(&key).ok_or_else(|| {
                        SmdError::new(
                            ErrorKind::RecoveryRequired,
                            format!(
                                "parsed block ({}, {}..{}) missing from replayed checkpoint",
                                key.0, key.1, key.2
                            ),
                        )
                    })?;
                    let rb = &replayed.blocks[&bid];
                    block_entries.push((
                        bid,
                        Revision::new(epoch_uuid, rb.source_revision.get())?,
                        Revision::new(epoch_uuid, rb.placement_revision.get())?,
                        Revision::new(epoch_uuid, rb.section_revision.get())?,
                    ));
                }
                Arc::new(LoadedDocument::build(
                    document_id,
                    entry.version_sequence,
                    replayed.source,
                    parsed,
                    block_entries,
                )?)
            }
            Err(StoreError::NotFound(_)) => {
                // No checkpoint yet for this document: load immutable SourceBuffer and align
                // with persisted live identities.
                let source = store
                    .load_source_buffer(entry.source_root)
                    .map_err(map_store_error)?;
                let flat = source
                    .try_to_source(smd_markdown::MAX_SOURCE_BYTES)
                    .map_err(|e| SmdError::new(ErrorKind::ResourceExhausted, e.to_string()))?;
                let parsed = ParsedDocument::parse(flat)
                    .map_err(|e| SmdError::new(ErrorKind::RecoveryRequired, e.to_string()))?;
                let live_ids: Vec<_> = store
                    .list_identities_for_document(document_id, true)
                    .map_err(map_store_error)?
                    .into_iter()
                    .filter(|r| {
                        r.created_sequence <= entry.version_sequence
                            && r.deleted_sequence
                                .is_none_or(|del| del > entry.version_sequence)
                    })
                    .collect();

                if live_ids.len() != parsed.blocks().len() {
                    return Err(SmdError::new(
                        ErrorKind::RecoveryRequired,
                        format!(
                            "persisted live identities ({}) disagree with parsed blocks ({}) without checkpoint",
                            live_ids.len(),
                            parsed.blocks().len()
                        ),
                    ));
                }
                let mut block_entries = Vec::with_capacity(live_ids.len());
                for (pb, id_rec) in parsed.blocks().iter().zip(live_ids) {
                    if block_kind_str(pb.kind) != id_rec.kind {
                        return Err(SmdError::new(
                            ErrorKind::RecoveryRequired,
                            format!(
                                "identity {} kind {:?} disagrees with parsed kind {:?}",
                                id_rec.object_id,
                                id_rec.kind,
                                block_kind_str(pb.kind)
                            ),
                        ));
                    }
                    block_entries.push((
                        id_rec.object_id,
                        Revision::new(epoch_uuid, id_rec.source_revision.get())?,
                        Revision::new(epoch_uuid, id_rec.placement_revision.get())?,
                        Revision::new(epoch_uuid, id_rec.section_revision.get())?,
                    ));
                }
                Arc::new(LoadedDocument::build(
                    document_id,
                    entry.version_sequence,
                    source,
                    parsed,
                    block_entries,
                )?)
            }
            Err(err) => return Err(map_store_error(err)),
        };

        entry.cache_loaded(Arc::clone(&loaded));
        Ok(loaded)
    }

    /// Diagnostic counters for warm hits, cold misses, cached snapshots, and resident docs.
    pub fn stats(&self) -> CatalogStats {
        let current = self.latest();
        let resident_documents = current
            .documents
            .iter()
            .filter(|(_, entry)| entry.loaded_if_resident().is_some())
            .count();
        let cached_snapshots = self.history.read().expect("snapshot history lock").len();
        CatalogStats {
            warm_hits: self.warm_hits.load(Ordering::Relaxed),
            cold_loads: self.cold_loads.load(Ordering::Relaxed),
            cached_snapshots,
            resident_documents,
        }
    }
}
