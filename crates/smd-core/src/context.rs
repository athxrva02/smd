//! Process-local context leases, per-context serialization (`CONTEXT_BUSY`),
//! quota accounting, observed read-set accumulation, scope guards, and deterministic
//! read-set freeze (SMD-0.1 §5, PROTOCOL.md §§3–4 & 10).

use crate::operation::DependencyKind;
use crate::scope::{DependencyKey, FrozenReadSet, ScopeDescriptor, ScopeHandle, ScopeSelector};
use crate::snapshot::{BlockMeta, SectionMeta, SnapshotCatalog, WorkspaceSnapshot};
use smd_store::DurableStore;
use smd_types::{
    BlockId, ContextId, DocumentId, ErrorKind, Limits, RelativePath, Result, Revision, SmdError,
    Snapshot,
};
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// Public lease summary returned by `open_context` / `renew_context`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextLease {
    pub context_id: ContextId,
    pub principal: String,
    pub snapshot: Snapshot,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub max_expires_at_ms: u64,
    pub read_set_generation: u64,
}

/// Outline item returned by a tracked context outline read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextOutlineItem {
    pub heading_id: BlockId,
    pub parent_heading_id: Option<BlockId>,
    pub level: u8,
    pub title: String,
    pub range: Range<usize>,
    pub content_revision: Revision,
    pub placement_revision: Revision,
    pub membership_revision: Revision,
}

/// Result of a tracked outline read, reporting explicit omissions and scope tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineReadResult {
    pub snapshot: Snapshot,
    pub document_id: DocumentId,
    pub items: Vec<ContextOutlineItem>,
    pub total_sections: usize,
    pub omitted: bool,
    pub scope: ScopeDescriptor,
    pub read_set_generation: u64,
}

/// Result of a tracked block read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockReadResult {
    pub snapshot: Snapshot,
    pub document_id: DocumentId,
    pub meta: BlockMeta,
    pub range: Range<usize>,
    pub markdown: String,
    pub raw: bool,
    pub read_set_generation: u64,
}

/// Result of a tracked section read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionReadResult {
    pub snapshot: Snapshot,
    pub document_id: DocumentId,
    pub meta: SectionMeta,
    pub markdown: String,
    pub read_set_generation: u64,
}

/// Result of a tracked range read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RangeReadResult {
    pub snapshot: Snapshot,
    pub document_id: DocumentId,
    pub range: Range<usize>,
    pub markdown: String,
    pub raw: bool,
    pub read_set_generation: u64,
}

/// RAII token representing one active operation on a context. Dropping it without
/// committing releases the `in_flight` serialization lock without adding untracked reads.
pub struct ContextOpGuard<'a> {
    manager: &'a ContextManager,
    context_id: ContextId,
    snapshot: Arc<WorkspaceSnapshot>,
    active: bool,
}

impl<'a> ContextOpGuard<'a> {
    pub fn snapshot(&self) -> &Arc<WorkspaceSnapshot> {
        &self.snapshot
    }

    /// Commit observed dependencies atomically (failing before adding any if the
    /// `dependencies_per_context` quota would be exceeded) and return the new
    /// `read_set_generation`.
    pub fn commit_reads(
        mut self,
        dependencies: impl IntoIterator<Item = (DependencyKey, Revision)>,
    ) -> Result<u64> {
        self.active = false;
        self.manager.finish_operation(self.context_id, dependencies)
    }
}

impl Drop for ContextOpGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.manager.abort_operation(self.context_id);
        }
    }
}

struct ActiveContext {
    principal: String,
    snapshot: Arc<WorkspaceSnapshot>,
    created_at_ms: u64,
    expires_at_ms: u64,
    max_expires_at_ms: u64,
    in_flight: bool,
    read_set_generation: u64,
    reads: BTreeMap<DependencyKey, Revision>,
}

/// Manages context leases, per-principal/workspace quotas, `CONTEXT_BUSY`
/// serialization, dependency accumulation, scope guards, and read-set freezes.
pub struct ContextManager {
    limits: Limits,
    contexts: Mutex<BTreeMap<ContextId, ActiveContext>>,
}

impl ContextManager {
    pub fn new(limits: Limits) -> Result<Self> {
        limits.validate()?;
        Ok(Self {
            limits,
            contexts: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Open a new context pinned to `snapshot` (evicting expired contexts first).
    pub fn open_context(
        &self,
        context_id: ContextId,
        principal: impl Into<String>,
        snapshot: Arc<WorkspaceSnapshot>,
        requested_lease_ms: Option<u64>,
        now_ms: u64,
    ) -> Result<ContextLease> {
        let principal = principal.into();
        if principal.is_empty() || principal.len() > 256 {
            return Err(SmdError::new(
                ErrorKind::Unauthorized,
                "principal must be 1..=256 bytes",
            ));
        }

        let mut map = self.contexts.lock().expect("context manager lock");
        // Evict idle expired contexts before quota admission; in-flight contexts stay
        // pinned until their active request finishes.
        map.retain(|_, ctx| ctx.in_flight || ctx.expires_at_ms > now_ms);

        if map.len() >= self.limits.contexts_per_workspace {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "workspace context limit reached",
            ));
        }
        let principal_count = map.values().filter(|c| c.principal == principal).count();
        if principal_count >= self.limits.contexts_per_principal {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "per-principal context limit reached",
            ));
        }
        if map.contains_key(&context_id) {
            return Err(SmdError::new(
                ErrorKind::InvalidIdentity,
                "context ID already active",
            ));
        }

        let lease_ms = requested_lease_ms
            .unwrap_or(self.limits.context_lease_ms)
            .clamp(1, self.limits.context_lease_ms);
        let expires_at_ms = now_ms.checked_add(lease_ms).ok_or_else(|| {
            SmdError::new(
                ErrorKind::ResourceExhausted,
                "context lease timestamp overflow",
            )
        })?;
        let max_expires_at_ms = now_ms
            .checked_add(self.limits.context_lifetime_ms)
            .ok_or_else(|| {
                SmdError::new(
                    ErrorKind::ResourceExhausted,
                    "context maximum lifetime timestamp overflow",
                )
            })?;
        let snapshot_id = snapshot.snapshot_id();

        map.insert(
            context_id,
            ActiveContext {
                principal: principal.clone(),
                snapshot,
                created_at_ms: now_ms,
                expires_at_ms,
                max_expires_at_ms,
                in_flight: false,
                read_set_generation: 0,
                reads: BTreeMap::new(),
            },
        );

        Ok(ContextLease {
            context_id,
            principal,
            snapshot: snapshot_id,
            created_at_ms: now_ms,
            expires_at_ms,
            max_expires_at_ms,
            read_set_generation: 0,
        })
    }

    /// Extend a live context lease up to its `max_expires_at_ms` lifetime ceiling.
    pub fn renew_context(
        &self,
        context_id: ContextId,
        principal: &str,
        extend_ms: u64,
        now_ms: u64,
    ) -> Result<ContextLease> {
        if extend_ms == 0 {
            return Err(SmdError::new(
                ErrorKind::InvalidRequest,
                "extend_ms must be positive",
            ));
        }
        let mut map = self.contexts.lock().expect("context manager lock");
        let Some(ctx) = map.get_mut(&context_id) else {
            return Err(SmdError::new(
                ErrorKind::ContextExpired,
                "context is unknown or expired",
            ));
        };
        if ctx.principal != principal {
            return Err(SmdError::new(
                ErrorKind::Unauthorized,
                "context belongs to another principal",
            ));
        }
        if ctx.expires_at_ms <= now_ms {
            if !ctx.in_flight {
                map.remove(&context_id);
            }
            return Err(SmdError::new(
                ErrorKind::ContextExpired,
                "context lease has expired",
            ));
        }
        if ctx.in_flight {
            return Err(SmdError::new(
                ErrorKind::ContextBusy,
                "another operation is in flight on this context",
            ));
        }
        let capped_extend = extend_ms.min(self.limits.context_lease_ms);
        let desired = now_ms.saturating_add(capped_extend);
        ctx.expires_at_ms = desired.min(ctx.max_expires_at_ms).max(ctx.expires_at_ms);

        Ok(ContextLease {
            context_id,
            principal: ctx.principal.clone(),
            snapshot: ctx.snapshot.snapshot_id(),
            created_at_ms: ctx.created_at_ms,
            expires_at_ms: ctx.expires_at_ms,
            max_expires_at_ms: ctx.max_expires_at_ms,
            read_set_generation: ctx.read_set_generation,
        })
    }

    /// Idempotently close a context (returns `true` even if already closed/unknown per PROTOCOL.md §10).
    pub fn close_context(&self, context_id: ContextId) -> bool {
        let mut map = self.contexts.lock().expect("context manager lock");
        map.remove(&context_id);
        true
    }

    /// Evict all idle expired contexts so pinned old snapshots can reclaim.
    pub fn evict_expired(&self, now_ms: u64) -> usize {
        let mut map = self.contexts.lock().expect("context manager lock");
        let before = map.len();
        map.retain(|_, ctx| ctx.in_flight || ctx.expires_at_ms > now_ms);
        before - map.len()
    }

    pub fn active_count(&self) -> usize {
        self.contexts.lock().expect("context manager lock").len()
    }

    /// Begin a serialized operation on `context_id`. Returns `CONTEXT_BUSY` if another
    /// operation is already running on the same context, `CONTEXT_EXPIRED` if expired,
    /// or a strong `Arc<WorkspaceSnapshot>` guard that remains valid even if the lease
    /// expires concurrently while the operation runs.
    pub fn begin_operation(
        &self,
        context_id: ContextId,
        principal: &str,
        now_ms: u64,
    ) -> Result<ContextOpGuard<'_>> {
        let mut map = self.contexts.lock().expect("context manager lock");
        let Some(ctx) = map.get_mut(&context_id) else {
            return Err(SmdError::new(
                ErrorKind::ContextExpired,
                "context is unknown or expired",
            ));
        };
        if ctx.principal != principal {
            return Err(SmdError::new(
                ErrorKind::Unauthorized,
                "context belongs to another principal",
            ));
        }
        if ctx.in_flight {
            return Err(SmdError::new(
                ErrorKind::ContextBusy,
                "concurrent operations on one context are not permitted in v0.1",
            ));
        }
        if ctx.expires_at_ms <= now_ms {
            map.remove(&context_id);
            return Err(SmdError::new(
                ErrorKind::ContextExpired,
                "context lease has expired",
            ));
        }
        ctx.in_flight = true;
        let snapshot = Arc::clone(&ctx.snapshot);
        Ok(ContextOpGuard {
            manager: self,
            context_id,
            snapshot,
            active: true,
        })
    }

    fn finish_operation(
        &self,
        context_id: ContextId,
        dependencies: impl IntoIterator<Item = (DependencyKey, Revision)>,
    ) -> Result<u64> {
        let mut map = self.contexts.lock().expect("context manager lock");
        let Some(ctx) = map.get_mut(&context_id) else {
            return Err(SmdError::new(
                ErrorKind::ContextExpired,
                "context was closed while operation was in flight",
            ));
        };
        ctx.in_flight = false;

        let incoming: Vec<(DependencyKey, Revision)> = dependencies.into_iter().collect();
        // Count how many genuinely new keys would be added BEFORE mutating, so we never
        // return an untracked read on quota overflow (PROTOCOL.md §3).
        let mut new_keys = 0usize;
        for (key, _) in &incoming {
            if !ctx.reads.contains_key(key) {
                new_keys += 1;
            }
        }
        if ctx.reads.len().saturating_add(new_keys) > self.limits.dependencies_per_context {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "context dependency quota exceeded",
            ));
        }
        for (key, rev) in incoming {
            ctx.reads.insert(key, rev);
        }
        ctx.read_set_generation = ctx.read_set_generation.saturating_add(1);
        Ok(ctx.read_set_generation)
    }

    fn abort_operation(&self, context_id: ContextId) {
        let mut map = self.contexts.lock().expect("context manager lock");
        if let Some(ctx) = map.get_mut(&context_id) {
            ctx.in_flight = false;
        }
    }

    /// Deterministically freeze the context's accumulated read set without closing
    /// the context (PROTOCOL.md §3). Later reads cannot mutate the returned `FrozenReadSet`.
    pub fn freeze_read_set(
        &self,
        context_id: ContextId,
        principal: &str,
        now_ms: u64,
    ) -> Result<FrozenReadSet> {
        let mut map = self.contexts.lock().expect("context manager lock");
        let Some(ctx) = map.get(&context_id) else {
            return Err(SmdError::new(
                ErrorKind::ContextExpired,
                "context is unknown or expired",
            ));
        };
        if ctx.principal != principal {
            return Err(SmdError::new(
                ErrorKind::Unauthorized,
                "context belongs to another principal",
            ));
        }
        if ctx.in_flight {
            return Err(SmdError::new(
                ErrorKind::ContextBusy,
                "cannot freeze read set while an operation is in flight",
            ));
        }
        if ctx.expires_at_ms <= now_ms {
            map.remove(&context_id);
            return Err(SmdError::new(
                ErrorKind::ContextExpired,
                "context lease has expired",
            ));
        }
        Ok(FrozenReadSet::from_map(
            ctx.read_set_generation,
            ctx.snapshot.snapshot_id(),
            &ctx.reads,
        ))
    }

    /// Tracked block read: records `block.source`, `block.placement`, and
    /// `document.references` (unless `raw == true`).
    #[allow(clippy::too_many_arguments)]
    pub fn read_block(
        &self,
        catalog: &SnapshotCatalog,
        store: &dyn DurableStore,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        block_id: BlockId,
        raw: bool,
        now_ms: u64,
    ) -> Result<BlockReadResult> {
        let guard = self.begin_operation(context_id, principal, now_ms)?;
        let snapshot = Arc::clone(guard.snapshot());
        let entry = snapshot.document_entry(document_id).ok_or_else(|| {
            SmdError::new(ErrorKind::TargetDeleted, "document not found in snapshot")
        })?;
        let doc = catalog.load_document(store, &snapshot, document_id)?;
        let (meta, range, markdown) = doc.read_block_source(block_id)?;
        let mut deps = vec![
            (
                DependencyKey::new(DependencyKind::BlockSource, block_id.to_string()),
                meta.source_revision,
            ),
            (
                DependencyKey::new(DependencyKind::BlockPlacement, block_id.to_string()),
                meta.placement_revision,
            ),
        ];
        if !raw {
            deps.push((
                DependencyKey::new(DependencyKind::DocumentReferences, document_id.to_string()),
                entry.references_revision,
            ));
        }
        let generation = guard.commit_reads(deps)?;
        Ok(BlockReadResult {
            snapshot: snapshot.snapshot_id(),
            document_id,
            meta,
            range,
            markdown,
            raw,
            read_set_generation: generation,
        })
    }

    /// Tracked section read: records `section.content`, `block.placement`, and `document.references`.
    #[allow(clippy::too_many_arguments)]
    pub fn read_section(
        &self,
        catalog: &SnapshotCatalog,
        store: &dyn DurableStore,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        section_id: BlockId,
        now_ms: u64,
    ) -> Result<SectionReadResult> {
        let guard = self.begin_operation(context_id, principal, now_ms)?;
        let snapshot = Arc::clone(guard.snapshot());
        let entry = snapshot.document_entry(document_id).ok_or_else(|| {
            SmdError::new(ErrorKind::TargetDeleted, "document not found in snapshot")
        })?;
        let doc = catalog.load_document(store, &snapshot, document_id)?;
        let (meta, markdown) = doc.read_section_source(section_id)?;
        let deps = vec![
            (
                DependencyKey::new(DependencyKind::SectionContent, section_id.to_string()),
                meta.content_revision,
            ),
            (
                DependencyKey::new(DependencyKind::BlockPlacement, section_id.to_string()),
                meta.placement_revision,
            ),
            (
                DependencyKey::new(DependencyKind::DocumentReferences, document_id.to_string()),
                entry.references_revision,
            ),
        ];
        let generation = guard.commit_reads(deps)?;
        Ok(SectionReadResult {
            snapshot: snapshot.snapshot_id(),
            document_id,
            meta,
            markdown,
            read_set_generation: generation,
        })
    }

    /// Tracked exact byte-range read: validates UTF-8/CRLF bounds and records
    /// `document.source` (plus `document.references` unless `raw == true`).
    #[allow(clippy::too_many_arguments)]
    pub fn read_range(
        &self,
        catalog: &SnapshotCatalog,
        store: &dyn DurableStore,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        range: Range<usize>,
        raw: bool,
        now_ms: u64,
    ) -> Result<RangeReadResult> {
        if range.end.saturating_sub(range.start) > self.limits.response_source_bytes {
            return Err(SmdError::new(
                ErrorKind::ResourceExhausted,
                "requested byte range exceeds response_source_bytes budget",
            ));
        }
        let guard = self.begin_operation(context_id, principal, now_ms)?;
        let snapshot = Arc::clone(guard.snapshot());
        let entry = snapshot.document_entry(document_id).ok_or_else(|| {
            SmdError::new(ErrorKind::TargetDeleted, "document not found in snapshot")
        })?;
        let doc = catalog.load_document(store, &snapshot, document_id)?;
        let markdown = doc.read_range(range.clone())?;
        let mut deps = vec![(
            DependencyKey::new(DependencyKind::DocumentSource, document_id.to_string()),
            entry.source_revision,
        )];
        if !raw {
            deps.push((
                DependencyKey::new(DependencyKind::DocumentReferences, document_id.to_string()),
                entry.references_revision,
            ));
        }
        let generation = guard.commit_reads(deps)?;
        Ok(RangeReadResult {
            snapshot: snapshot.snapshot_id(),
            document_id,
            range,
            markdown,
            raw,
            read_set_generation: generation,
        })
    }

    /// Tracked outline read with depth/limit bounds and explicit omission reporting.
    /// Records `scope.membership` for the document scope plus `block.source` for returned headings.
    #[allow(clippy::too_many_arguments)]
    pub fn read_outline(
        &self,
        catalog: &SnapshotCatalog,
        store: &dyn DurableStore,
        context_id: ContextId,
        principal: &str,
        document_id: DocumentId,
        max_depth: u8,
        limit: usize,
        now_ms: u64,
    ) -> Result<OutlineReadResult> {
        if max_depth == 0 || max_depth > 64 {
            return Err(SmdError::new(
                ErrorKind::InvalidRequest,
                "outline depth must be in 1..=64",
            ));
        }
        if limit == 0 || limit > 1_000 {
            return Err(SmdError::new(
                ErrorKind::InvalidRequest,
                "outline limit must be in 1..=1000",
            ));
        }
        let guard = self.begin_operation(context_id, principal, now_ms)?;
        let snapshot = Arc::clone(guard.snapshot());
        let entry = snapshot.document_entry(document_id).ok_or_else(|| {
            SmdError::new(ErrorKind::TargetDeleted, "document not found in snapshot")
        })?;
        let doc = catalog.load_document(store, &snapshot, document_id)?;

        let total_sections = doc.section_order.len();
        let mut items = Vec::new();
        let mut omitted = false;
        let mut deps = Vec::new();

        let selector = ScopeSelector::Document { document_id };
        let handle = ScopeHandle::derive(snapshot.workspace_id, &selector);
        catalog.register_scope(handle.clone(), selector.clone());
        let scope = ScopeDescriptor {
            handle,
            selector,
            membership_revision: entry.membership_revision,
            content_revision: entry.source_revision,
        };
        deps.push((
            DependencyKey::new(DependencyKind::ScopeMembership, scope.handle.to_string()),
            scope.membership_revision,
        ));

        for &heading_id in &doc.section_order {
            let Some(sec) = doc.sections.get(&heading_id) else {
                continue;
            };
            if sec.level > max_depth {
                omitted = true;
                continue;
            }
            if items.len() >= limit {
                omitted = true;
                break;
            }
            if let Some(bm) = doc.blocks.get(&heading_id) {
                deps.push((
                    DependencyKey::new(DependencyKind::BlockSource, heading_id.to_string()),
                    bm.source_revision,
                ));
            }
            items.push(ContextOutlineItem {
                heading_id: sec.heading_id,
                parent_heading_id: sec.parent_heading_id,
                level: sec.level,
                title: sec.title.clone(),
                range: sec.range.clone(),
                content_revision: sec.content_revision,
                placement_revision: sec.placement_revision,
                membership_revision: sec.membership_revision,
            });
        }

        let generation = guard.commit_reads(deps)?;
        Ok(OutlineReadResult {
            snapshot: snapshot.snapshot_id(),
            document_id,
            items,
            total_sections,
            omitted,
            scope,
            read_set_generation: generation,
        })
    }

    /// Resolve a `ScopeSelector` to a deterministic engine-issued `ScopeHandle` and
    /// record conservative `scope.membership` and `scope.content` query guards
    /// (SMD-0.1 §5).
    pub fn observe_scope(
        &self,
        catalog: &SnapshotCatalog,
        store: &dyn DurableStore,
        context_id: ContextId,
        principal: &str,
        selector: ScopeSelector,
        now_ms: u64,
    ) -> Result<(ScopeDescriptor, u64)> {
        let guard = self.begin_operation(context_id, principal, now_ms)?;
        let snapshot = Arc::clone(guard.snapshot());
        let handle = ScopeHandle::derive(snapshot.workspace_id, &selector);
        catalog.register_scope(handle.clone(), selector.clone());

        let (membership_revision, content_revision) = match &selector {
            ScopeSelector::Workspace => (
                snapshot.catalog_revision,
                snapshot.workspace_content_revision,
            ),
            ScopeSelector::Document { document_id } => {
                let entry = snapshot.document_entry(*document_id).ok_or_else(|| {
                    SmdError::new(ErrorKind::TargetDeleted, "document not found in snapshot")
                })?;
                (entry.membership_revision, entry.source_revision)
            }
            ScopeSelector::Section {
                document_id,
                section_id,
            } => {
                let doc = catalog.load_document(store, &snapshot, *document_id)?;
                let sec = doc.sections.get(section_id).ok_or_else(|| {
                    SmdError::new(ErrorKind::TargetDeleted, "section not found in snapshot")
                })?;
                (sec.membership_revision, sec.content_revision)
            }
            ScopeSelector::PathPrefix { prefix } => {
                // Conservative guard for path-prefix queries: catalog membership plus
                // maximum source revision among matching live documents (or workspace catalog).
                let prefix_str = prefix.as_str();
                let mut max_content = snapshot.catalog_revision;
                for (_, entry) in snapshot.documents.iter() {
                    if path_matches_prefix(&entry.path, prefix_str)
                        && entry.source_revision > max_content
                    {
                        max_content = entry.source_revision;
                    }
                }
                (snapshot.catalog_revision, max_content)
            }
        };

        let descriptor = ScopeDescriptor {
            handle: handle.clone(),
            selector,
            membership_revision,
            content_revision,
        };
        let generation = guard.commit_reads([
            (
                DependencyKey::new(DependencyKind::ScopeMembership, handle.to_string()),
                membership_revision,
            ),
            (
                DependencyKey::new(DependencyKind::ScopeContent, handle.to_string()),
                content_revision,
            ),
        ])?;
        Ok((descriptor, generation))
    }

    /// Record a `workspace.catalog` dependency for listing or existence checks.
    pub fn observe_catalog(
        &self,
        context_id: ContextId,
        principal: &str,
        now_ms: u64,
    ) -> Result<(Revision, u64)> {
        let guard = self.begin_operation(context_id, principal, now_ms)?;
        let snapshot = Arc::clone(guard.snapshot());
        let rev = snapshot.catalog_revision;
        let ws_target = snapshot.workspace_id.to_string();
        let generation = guard.commit_reads([(
            DependencyKey::new(DependencyKind::WorkspaceCatalog, ws_target),
            rev,
        )])?;
        Ok((rev, generation))
    }

    /// Record a `derived.artifact` dependency observed by the context.
    pub fn observe_derived_artifact(
        &self,
        context_id: ContextId,
        principal: &str,
        artifact_id: Uuid,
        revision: Revision,
        now_ms: u64,
    ) -> Result<u64> {
        let guard = self.begin_operation(context_id, principal, now_ms)?;
        let target = format!("art_{}", artifact_id.hyphenated());
        guard.commit_reads([(
            DependencyKey::new(DependencyKind::DerivedArtifact, target),
            revision,
        )])
    }
}

fn path_matches_prefix(path: &RelativePath, prefix: &str) -> bool {
    let p = path.as_str();
    p == prefix
        || p.strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}
