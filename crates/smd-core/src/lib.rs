//! Sequential, in-memory SMD reference interpreter.
//!
//! This crate is an executable behavioral baseline, **not** the durable local
//! profile. Its proposals, history and retry outcomes disappear on process exit.
//! Source/index cloning and full parsing are deliberate reference-model costs.

pub mod context;
pub mod engine;
pub mod events;
mod operation;
mod prepare;
pub mod scope;
pub mod snapshot;

pub use context::{
    BlockReadResult, ContextLease, ContextManager, ContextOpGuard, ContextOutlineItem,
    OutlineReadResult, RangeReadResult, SectionReadResult,
};
pub use engine::{
    DurableCommitOutcome, DurableEngine, DurableProposalReceipt, EngineConfig, EngineFailpoint,
    EngineFaultInjector,
};
pub use events::{EventCursor, EventLog, EventPage, InvalidationEvent};
pub use operation::{DependencyKind, Operation, Precondition, ProposalRequest, Splice};
pub use scope::{DependencyKey, FrozenReadSet, ScopeDescriptor, ScopeHandle, ScopeSelector};
pub use snapshot::{
    BlockMeta, CatalogStats, DocumentEntry, LoadedDocument, SectionMeta, SnapshotCatalog,
    TombstoneInfo, WorkspaceSnapshot,
};

use smd_markdown::{BlockKind, ParsedDocument};
use smd_types::{
    BlockId, ContextId, Dialect, DocumentId, ErrorKind, ProposalId, RelativePath, Result, Revision,
    SmdError, TransactionId, WorkspaceId,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub trait Clock: Send + Sync {
    fn now_millis(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_millis(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| {
                u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
            })
    }
}

pub trait IdSource: Send {
    fn next_uuid(&mut self) -> Uuid;
}

pub struct RandomIds;

impl IdSource for RandomIds {
    fn next_uuid(&mut self) -> Uuid {
        Uuid::new_v4()
    }
}

/// Deterministic UUIDv4-shaped IDs for reproducible traces; not a production RNG.
pub struct DeterministicIds {
    counter: u128,
}

impl DeterministicIds {
    pub fn new(seed: u64) -> Self {
        Self {
            counter: u128::from(seed) << 64,
        }
    }
}

impl IdSource for DeterministicIds {
    fn next_uuid(&mut self) -> Uuid {
        self.counter = self.counter.wrapping_add(1);
        let mut bytes = self.counter.to_be_bytes();
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Uuid::from_bytes(bytes)
    }
}

#[derive(Clone, Debug)]
pub struct ReferenceConfig {
    pub context_lease_ms: u64,
    pub max_contexts: usize,
    pub max_proposals: usize,
    pub max_dependencies: usize,
    pub max_operations: usize,
    pub max_documents_per_transaction: usize,
    pub max_document_bytes: usize,
    pub max_changed_bytes: usize,
}

impl Default for ReferenceConfig {
    fn default() -> Self {
        Self {
            context_lease_ms: 60_000,
            max_contexts: 256,
            max_proposals: 4096,
            max_dependencies: 4_096,
            max_operations: 128,
            max_documents_per_transaction: 32,
            max_document_bytes: 100 * 1024 * 1024,
            max_changed_bytes: 4 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BlockView {
    pub id: BlockId,
    pub document_id: DocumentId,
    pub kind: BlockKind,
    pub range: Range<usize>,
    pub markdown: String,
    pub source_revision: Revision,
    pub placement_revision: Revision,
}

#[derive(Clone, Debug)]
pub struct SectionView {
    pub id: BlockId,
    pub parent_id: Option<BlockId>,
    pub level: u8,
    pub title: String,
    pub range: Range<usize>,
    pub markdown: String,
    pub content_revision: Revision,
    pub placement_revision: Revision,
    pub membership_revision: Revision,
}

#[derive(Clone, Debug)]
pub struct DocumentView {
    pub id: DocumentId,
    pub path: String,
    pub markdown: String,
    pub source_revision: Revision,
    pub path_revision: Revision,
    pub references_revision: Revision,
    pub membership_revision: Revision,
    pub blocks: Vec<BlockView>,
    pub sections: Vec<SectionView>,
}

#[derive(Clone, Debug)]
pub struct RetainedProposal {
    pub id: ProposalId,
    pub commit_ticket: String,
    pub base_sequence: u64,
    /// Explicitly false: this reference model has no durable store.
    pub durable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitStatus {
    Accepted,
    NoChange,
}

#[derive(Clone, Debug)]
pub struct CommitOutcome {
    pub status: CommitStatus,
    pub transaction_id: Option<TransactionId>,
    pub sequence: u64,
    pub changed_documents: Vec<DocumentId>,
    pub created_documents: Vec<DocumentId>,
    pub replayed: bool,
    pub durable: bool,
}

#[derive(Clone)]
struct IdentifiedBlock {
    id: BlockId,
    source_revision: Revision,
    placement_revision: Revision,
}

#[derive(Clone)]
struct IdentifiedSection {
    content_revision: Revision,
    membership_revision: Revision,
}

#[derive(Clone)]
struct Document {
    id: DocumentId,
    path: RelativePath,
    parsed: ParsedDocument,
    source_revision: Revision,
    path_revision: Revision,
    references_revision: Revision,
    membership_revision: Revision,
    blocks: Vec<IdentifiedBlock>,
    sections: Vec<IdentifiedSection>,
}

#[derive(Clone)]
struct State {
    sequence: u64,
    catalog_revision: Revision,
    documents: BTreeMap<DocumentId, Arc<Document>>,
    tombstones: BTreeSet<BlockId>,
    deleted_documents: BTreeSet<DocumentId>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    kind: DependencyKind,
    target: String,
}

struct Context {
    snapshot: Arc<State>,
    expires: u64,
    reads: BTreeMap<Key, Revision>,
}

#[derive(Clone)]
struct Proposal {
    request: ProposalRequest,
    reads: BTreeMap<Key, Revision>,
    snapshot: Arc<State>,
    ticket: String,
}

pub struct ReferenceEngine {
    pub workspace_id: WorkspaceId,
    pub epoch: Uuid,
    config: ReferenceConfig,
    clock: Box<dyn Clock>,
    ids: Box<dyn IdSource>,
    head: Arc<State>,
    contexts: BTreeMap<ContextId, Context>,
    proposals: BTreeMap<ProposalId, Proposal>,
    outcomes: BTreeMap<String, Result<CommitOutcome>>,
}

impl ReferenceEngine {
    pub fn new() -> Result<Self> {
        Self::with_sources(
            ReferenceConfig::default(),
            Box::new(SystemClock),
            Box::new(RandomIds),
        )
    }

    pub fn with_sources(
        config: ReferenceConfig,
        clock: Box<dyn Clock>,
        mut ids: Box<dyn IdSource>,
    ) -> Result<Self> {
        let workspace_id = WorkspaceId::from_uuid(ids.next_uuid())?;
        let epoch = ids.next_uuid();
        let initial = Revision::new(epoch, 0)?;
        Ok(Self {
            workspace_id,
            epoch,
            config,
            clock,
            ids,
            head: Arc::new(State {
                sequence: 0,
                catalog_revision: initial,
                documents: BTreeMap::new(),
                tombstones: BTreeSet::new(),
                deleted_documents: BTreeSet::new(),
            }),
            contexts: BTreeMap::new(),
            proposals: BTreeMap::new(),
            outcomes: BTreeMap::new(),
        })
    }

    pub fn sequence(&self) -> u64 {
        self.head.sequence
    }
    pub fn catalog_revision(&self) -> Revision {
        self.head.catalog_revision
    }

    /// Bootstrap/import helper. This does not write or project a filesystem file.
    pub fn import(
        &mut self,
        path: impl Into<String>,
        markdown: impl Into<String>,
    ) -> Result<DocumentId> {
        let path = RelativePath::new(path)?;
        self.ensure_path_free(&self.head, path.as_str(), None)?;
        let markdown = markdown.into();
        self.check_size(markdown.len())?;
        let revision = self.next_revision()?;
        let id = DocumentId::from_uuid(self.ids.next_uuid())?;
        let document = self.make_document(id, path, &markdown, revision)?;
        let mut state = (*self.head).clone();
        state.sequence = revision.sequence();
        state.catalog_revision = revision;
        state.documents.insert(id, Arc::new(document));
        self.head = Arc::new(state);
        Ok(id)
    }

    pub fn open_context(&mut self) -> Result<ContextId> {
        let now = self.clock.now_millis();
        self.contexts.retain(|_, context| context.expires > now);
        if self.contexts.len() >= self.config.max_contexts {
            return Err(error(ErrorKind::ResourceExhausted, "context limit reached"));
        }
        let expires = now
            .checked_add(self.config.context_lease_ms)
            .ok_or_else(|| error(ErrorKind::ResourceExhausted, "context deadline overflow"))?;
        let id = ContextId::from_uuid(self.ids.next_uuid())?;
        self.contexts.insert(
            id,
            Context {
                snapshot: Arc::clone(&self.head),
                expires,
                reads: BTreeMap::new(),
            },
        );
        Ok(id)
    }

    pub fn close_context(&mut self, id: ContextId) {
        self.contexts.remove(&id);
    }

    /// Untracked administration view. Agent workflows use the context read methods.
    pub fn document(&self, id: DocumentId) -> Result<DocumentView> {
        self.document_at(&self.head, id)
            .map(|document| document.view())
    }

    pub fn documents(&self) -> Vec<DocumentView> {
        self.head
            .documents
            .values()
            .map(|document| document.view())
            .collect()
    }

    pub fn read_document(&mut self, context: ContextId, id: DocumentId) -> Result<DocumentView> {
        let snapshot = self.context_snapshot(context)?;
        let document = self.document_at(&snapshot, id)?;
        let view = document.view();
        self.record(
            context,
            vec![
                (
                    DependencyKind::DocumentSource,
                    id.to_string(),
                    document.source_revision,
                ),
                (
                    DependencyKind::DocumentPath,
                    id.to_string(),
                    document.path_revision,
                ),
                (
                    DependencyKind::DocumentReferences,
                    id.to_string(),
                    document.references_revision,
                ),
            ],
        )?;
        Ok(view)
    }

    pub fn read_block(
        &mut self,
        context: ContextId,
        document_id: DocumentId,
        block_id: BlockId,
        raw: bool,
    ) -> Result<BlockView> {
        let snapshot = self.context_snapshot(context)?;
        let document = self.document_at(&snapshot, document_id)?;
        let index = document.block_index(block_id)?;
        let view = document.block_view(index);
        let mut reads = vec![
            (
                DependencyKind::BlockSource,
                block_id.to_string(),
                view.source_revision,
            ),
            (
                DependencyKind::BlockPlacement,
                block_id.to_string(),
                view.placement_revision,
            ),
        ];
        if !raw {
            reads.push((
                DependencyKind::DocumentReferences,
                document_id.to_string(),
                document.references_revision,
            ));
        }
        self.record(context, reads)?;
        Ok(view)
    }

    pub fn read_section(
        &mut self,
        context: ContextId,
        document_id: DocumentId,
        section_id: BlockId,
    ) -> Result<SectionView> {
        let snapshot = self.context_snapshot(context)?;
        let document = self.document_at(&snapshot, document_id)?;
        let index = document.section_index(section_id)?;
        let view = document.section_view(index);
        self.record(
            context,
            vec![
                (
                    DependencyKind::SectionContent,
                    section_id.to_string(),
                    view.content_revision,
                ),
                (
                    DependencyKind::BlockPlacement,
                    section_id.to_string(),
                    view.placement_revision,
                ),
                (
                    DependencyKind::DocumentReferences,
                    document_id.to_string(),
                    document.references_revision,
                ),
            ],
        )?;
        Ok(view)
    }

    pub fn outline(
        &mut self,
        context: ContextId,
        document_id: DocumentId,
    ) -> Result<Vec<SectionView>> {
        let snapshot = self.context_snapshot(context)?;
        let document = self.document_at(&snapshot, document_id)?;
        let views: Vec<_> = (0..document.sections.len())
            .map(|index| document.section_view(index))
            .collect();
        let mut reads = vec![(
            DependencyKind::ScopeMembership,
            document_id.to_string(),
            document.membership_revision,
        )];
        for section in document.parsed.sections() {
            let block = &document.blocks[section.heading];
            reads.push((
                DependencyKind::BlockSource,
                block.id.to_string(),
                block.source_revision,
            ));
        }
        // This reference API returns full SectionViews, including their bodies.
        // Consequently its read guard must cover all returned section content,
        // not just the outline titles/membership.
        for section in &views {
            reads.push((
                DependencyKind::SectionContent,
                section.id.to_string(),
                section.content_revision,
            ));
        }
        reads.push((
            DependencyKind::DocumentReferences,
            document_id.to_string(),
            document.references_revision,
        ));
        self.record(context, reads)?;
        Ok(views)
    }

    pub fn observe_catalog(&mut self, context: ContextId) -> Result<Revision> {
        let snapshot = self.context_snapshot(context)?;
        let revision = snapshot.catalog_revision;
        self.record(
            context,
            vec![(
                DependencyKind::WorkspaceCatalog,
                self.workspace_id.to_string(),
                revision,
            )],
        )?;
        Ok(revision)
    }

    pub fn propose(&mut self, request: ProposalRequest) -> Result<RetainedProposal> {
        if self.proposals.len() >= self.config.max_proposals {
            return Err(error(
                ErrorKind::ResourceExhausted,
                "reference proposal/outcome retention limit reached",
            ));
        }
        if request.proposal_ticket.is_some() {
            return Err(error(
                ErrorKind::UnsupportedOperation,
                "reference model does not issue proposal-creation tickets",
            ));
        }
        if request.operations.is_empty() || request.operations.len() > self.config.max_operations {
            return Err(error(
                ErrorKind::ResourceExhausted,
                "operation count must be within configured bounds",
            ));
        }
        let changed = request
            .operations
            .iter()
            .try_fold(0usize, |sum, op| sum.checked_add(op.changed_bytes()))
            .ok_or_else(|| error(ErrorKind::ResourceExhausted, "changed byte count overflow"))?;
        if changed > self.config.max_changed_bytes {
            return Err(error(
                ErrorKind::ResourceExhausted,
                "proposal changed-byte limit exceeded",
            ));
        }
        let count = request
            .operations
            .iter()
            .filter_map(Operation::document_id)
            .collect::<BTreeSet<_>>()
            .len()
            + request
                .operations
                .iter()
                .filter(|op| matches!(op, Operation::CreateDocument { .. }))
                .count();
        if count > self.config.max_documents_per_transaction {
            return Err(error(
                ErrorKind::ResourceExhausted,
                "transaction document limit exceeded",
            ));
        }
        let snapshot = self.context_snapshot(request.context_id)?;
        let mut reads = self
            .contexts
            .get(&request.context_id)
            .ok_or_else(|| error(ErrorKind::ContextExpired, "context missing"))?
            .reads
            .clone();
        for condition in &request.additional_preconditions {
            let key = Key {
                kind: condition.kind,
                target: condition.target_id.clone(),
            };
            if let Some(previous) = reads.insert(key, condition.revision)
                && previous != condition.revision
            {
                return Err(error(
                    ErrorKind::StaleRead,
                    "additional precondition cannot override observed revision",
                ));
            }
        }
        if reads.len() > self.config.max_dependencies {
            return Err(error(
                ErrorKind::ResourceExhausted,
                "dependency limit exceeded",
            ));
        }
        if let Some(parent) = request.parent_proposal_id
            && !self.proposals.contains_key(&parent)
        {
            return Err(error(
                ErrorKind::InvalidRequest,
                "parent proposal does not exist",
            ));
        }
        let id = ProposalId::from_uuid(self.ids.next_uuid())?;
        let ticket = format!("reference-only:{}", self.ids.next_uuid());
        let base_sequence = snapshot.sequence;
        self.proposals.insert(
            id,
            Proposal {
                request,
                reads,
                snapshot,
                ticket: ticket.clone(),
            },
        );
        Ok(RetainedProposal {
            id,
            commit_ticket: ticket,
            base_sequence,
            durable: false,
        })
    }

    pub fn commit(&mut self, proposal_id: ProposalId, ticket: &str) -> Result<CommitOutcome> {
        let proposal = self
            .proposals
            .get(&proposal_id)
            .cloned()
            .ok_or_else(|| error(ErrorKind::InvalidRequest, "proposal does not exist"))?;
        if proposal.ticket != ticket {
            return Err(error(
                ErrorKind::IdempotencyMismatch,
                "ticket belongs to another proposal",
            ));
        }
        if let Some(outcome) = self.outcomes.get(ticket) {
            return outcome.clone().map(|mut result| {
                result.replayed = true;
                result
            });
        }
        let outcome = self.apply_proposal(&proposal);
        self.outcomes.insert(ticket.to_owned(), outcome.clone());
        outcome
    }

    fn context_snapshot(&self, id: ContextId) -> Result<Arc<State>> {
        let context = self
            .contexts
            .get(&id)
            .ok_or_else(|| error(ErrorKind::ContextExpired, "context not found"))?;
        if context.expires <= self.clock.now_millis() {
            return Err(error(ErrorKind::ContextExpired, "context lease expired"));
        }
        Ok(Arc::clone(&context.snapshot))
    }

    fn record(
        &mut self,
        id: ContextId,
        reads: Vec<(DependencyKind, String, Revision)>,
    ) -> Result<()> {
        let context = self
            .contexts
            .get_mut(&id)
            .ok_or_else(|| error(ErrorKind::ContextExpired, "context missing"))?;
        let mut next = context.reads.clone();
        for (kind, target, revision) in reads {
            next.insert(Key { kind, target }, revision);
        }
        if next.len() > self.config.max_dependencies {
            return Err(error(
                ErrorKind::ResourceExhausted,
                "dependency limit exceeded before read delivery",
            ));
        }
        context.reads = next;
        Ok(())
    }

    fn next_revision(&self) -> Result<Revision> {
        let sequence = self
            .head
            .sequence
            .checked_add(1)
            .ok_or_else(|| error(ErrorKind::ResourceExhausted, "sequence overflow"))?;
        Revision::new(self.epoch, sequence)
    }

    fn check_size(&self, bytes: usize) -> Result<()> {
        if bytes > self.config.max_document_bytes {
            return Err(error(
                ErrorKind::ResourceExhausted,
                "document size limit exceeded",
            ));
        }
        Ok(())
    }

    fn document_at<'a>(&self, state: &'a State, id: DocumentId) -> Result<&'a Document> {
        state
            .documents
            .get(&id)
            .map(AsRef::as_ref)
            .ok_or_else(|| error(ErrorKind::TargetDeleted, "document is absent or deleted"))
    }

    fn ensure_path_free(
        &self,
        state: &State,
        path: &str,
        except: Option<DocumentId>,
    ) -> Result<()> {
        if state
            .documents
            .values()
            .any(|doc| doc.path.as_str() == path && Some(doc.id) != except)
        {
            return Err(error(
                ErrorKind::WriteConflict,
                "destination path already exists",
            ));
        }
        Ok(())
    }

    fn make_document(
        &mut self,
        id: DocumentId,
        path: RelativePath,
        source: &str,
        revision: Revision,
    ) -> Result<Document> {
        let parsed = parse(source)?;
        let mut blocks = Vec::with_capacity(parsed.blocks().len());
        for _ in parsed.blocks() {
            blocks.push(IdentifiedBlock {
                id: BlockId::from_uuid(self.ids.next_uuid())?,
                source_revision: revision,
                placement_revision: revision,
            });
        }
        let sections = parsed
            .sections()
            .iter()
            .map(|_| IdentifiedSection {
                content_revision: revision,
                membership_revision: revision,
            })
            .collect();
        Ok(Document {
            id,
            path,
            parsed,
            source_revision: revision,
            path_revision: revision,
            references_revision: revision,
            membership_revision: revision,
            blocks,
            sections,
        })
    }
}

impl Document {
    fn block_index(&self, id: BlockId) -> Result<usize> {
        self.blocks
            .iter()
            .position(|block| block.id == id)
            .ok_or_else(|| error(ErrorKind::TargetDeleted, "block is absent or tombstoned"))
    }
    fn section_index(&self, id: BlockId) -> Result<usize> {
        self.parsed
            .sections()
            .iter()
            .position(|section| self.blocks[section.heading].id == id)
            .ok_or_else(|| error(ErrorKind::TargetDeleted, "section is absent or tombstoned"))
    }
    fn block_view(&self, index: usize) -> BlockView {
        let block = &self.parsed.blocks()[index];
        let identity = &self.blocks[index];
        BlockView {
            id: identity.id,
            document_id: self.id,
            kind: block.kind,
            range: block.range.clone(),
            markdown: self.parsed.source()[block.range.clone()].to_owned(),
            source_revision: identity.source_revision,
            placement_revision: identity.placement_revision,
        }
    }
    fn section_view(&self, index: usize) -> SectionView {
        let section = &self.parsed.sections()[index];
        let identity = &self.sections[index];
        SectionView {
            id: self.blocks[section.heading].id,
            parent_id: section.parent.map(|local| self.blocks[local].id),
            level: section.level,
            title: section.title.clone(),
            range: section.range.clone(),
            markdown: self.parsed.source()[section.range.clone()].to_owned(),
            content_revision: identity.content_revision,
            placement_revision: self.blocks[section.heading].placement_revision,
            membership_revision: identity.membership_revision,
        }
    }
    fn view(&self) -> DocumentView {
        DocumentView {
            id: self.id,
            path: self.path.as_str().to_owned(),
            markdown: self.parsed.source().to_owned(),
            source_revision: self.source_revision,
            path_revision: self.path_revision,
            references_revision: self.references_revision,
            membership_revision: self.membership_revision,
            blocks: (0..self.blocks.len()).map(|i| self.block_view(i)).collect(),
            sections: (0..self.sections.len())
                .map(|i| self.section_view(i))
                .collect(),
        }
    }
}

fn error(kind: ErrorKind, message: impl Into<String>) -> SmdError {
    SmdError::new(kind, message)
}
fn parse(source: &str) -> Result<ParsedDocument> {
    ParsedDocument::parse(Arc::<str>::from(source))
        .map_err(|e| error(ErrorKind::StructureChanged, e.to_string()))
}

fn kind_name(kind: BlockKind) -> &'static str {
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

#[derive(Clone)]
struct Edit {
    range: Range<usize>,
    text: String,
}

#[derive(Default)]
struct Changes {
    edits: Vec<Edit>,
    /// Explicit replacement targets retain identity only if exact resulting kind/range match.
    replace_targets: BTreeSet<BlockId>,
    moves: Vec<(Range<usize>, usize)>,
    allow_restructure: bool,
    expected_sections: Vec<SectionShape>,
}

struct SectionShape {
    at: usize,
    bytes: usize,
    level: u8,
    parent: Option<BlockId>,
    old_id: Option<BlockId>,
}

impl ReferenceEngine {
    fn check_expected(&self, base: &State, key: Key, expected: Revision) -> Result<()> {
        if self.revision_for(base, &key) != Some(expected)
            || self.revision_for(&self.head, &key) != Some(expected)
        {
            return Err(error(
                ErrorKind::WriteConflict,
                format!("write precondition changed: {:?} {}", key.kind, key.target),
            ));
        }
        Ok(())
    }

    fn revision_for(&self, state: &State, key: &Key) -> Option<Revision> {
        use DependencyKind as D;
        if key.kind == D::WorkspaceCatalog {
            return (key.target == self.workspace_id.to_string()).then_some(state.catalog_revision);
        }
        if let Ok(id) = key.target.parse::<DocumentId>() {
            let doc = state.documents.get(&id)?;
            return match key.kind {
                D::DocumentSource | D::ScopeContent => Some(doc.source_revision),
                D::DocumentPath => Some(doc.path_revision),
                D::DocumentReferences => Some(doc.references_revision),
                D::ScopeMembership => Some(doc.membership_revision),
                _ => None,
            };
        }
        let id = key.target.parse::<BlockId>().ok()?;
        for document in state.documents.values() {
            if let Some(index) = document.blocks.iter().position(|block| block.id == id) {
                return match key.kind {
                    D::BlockSource => Some(document.blocks[index].source_revision),
                    D::BlockPlacement => Some(document.blocks[index].placement_revision),
                    D::SectionContent | D::ScopeContent => document
                        .section_index(id)
                        .ok()
                        .map(|i| document.sections[i].content_revision),
                    D::ScopeMembership => document
                        .section_index(id)
                        .ok()
                        .map(|i| document.sections[i].membership_revision),
                    _ => None,
                };
            }
        }
        None
    }

    fn require(
        &self,
        base: &State,
        kind: DependencyKind,
        target: impl ToString,
        revision: Revision,
    ) -> Result<()> {
        self.check_expected(
            base,
            Key {
                kind,
                target: target.to_string(),
            },
            revision,
        )
    }

    fn apply_proposal(&mut self, proposal: &Proposal) -> Result<CommitOutcome> {
        use DependencyKind as D;
        // Resolve operations against the base and current state before validating reads.
        // Whole candidate publication occurs only after every operation passes.
        let mut changes: BTreeMap<DocumentId, Changes> = BTreeMap::new();
        let mut creates = Vec::new();
        let mut renames = BTreeMap::new();
        let mut deletes = BTreeSet::new();
        for operation in &proposal.request.operations {
            if let Some(doc_id) = operation.document_id() {
                self.document_at(&proposal.snapshot, doc_id)?;
                self.document_at(&self.head, doc_id)?;
            }
            match operation {
                Operation::CreateDocument {
                    path,
                    expected_catalog,
                    dialect,
                    markdown,
                } => {
                    if *dialect != Dialect::CommonMark {
                        return Err(error(
                            ErrorKind::UnsupportedOperation,
                            "GFM profile is not enabled in reference model",
                        ));
                    }
                    self.require(
                        &proposal.snapshot,
                        D::WorkspaceCatalog,
                        self.workspace_id,
                        *expected_catalog,
                    )?;
                    let path = RelativePath::new(path.clone())?;
                    self.ensure_path_free(&self.head, path.as_str(), None)?;
                    if creates
                        .iter()
                        .any(|(existing, _): &(RelativePath, String)| {
                            existing.as_str() == path.as_str()
                        })
                    {
                        return Err(error(
                            ErrorKind::WriteConflict,
                            "duplicate destination in transaction",
                        ));
                    }
                    self.check_size(markdown.len())?;
                    creates.push((path, markdown.clone()));
                }
                Operation::RenameDocument {
                    document_id,
                    expected_path,
                    expected_catalog,
                    new_path,
                } => {
                    self.require(
                        &proposal.snapshot,
                        D::DocumentPath,
                        document_id,
                        *expected_path,
                    )?;
                    self.require(
                        &proposal.snapshot,
                        D::WorkspaceCatalog,
                        self.workspace_id,
                        *expected_catalog,
                    )?;
                    let path = RelativePath::new(new_path.clone())?;
                    self.ensure_path_free(&self.head, path.as_str(), Some(*document_id))?;
                    if renames.insert(*document_id, path).is_some() {
                        return Err(error(
                            ErrorKind::InvalidRequest,
                            "multiple renames of one document",
                        ));
                    }
                }
                Operation::DeleteDocument {
                    document_id,
                    expected_source,
                    expected_path,
                    expected_catalog,
                } => {
                    self.require(
                        &proposal.snapshot,
                        D::DocumentSource,
                        document_id,
                        *expected_source,
                    )?;
                    self.require(
                        &proposal.snapshot,
                        D::DocumentPath,
                        document_id,
                        *expected_path,
                    )?;
                    self.require(
                        &proposal.snapshot,
                        D::WorkspaceCatalog,
                        self.workspace_id,
                        *expected_catalog,
                    )?;
                    if !deletes.insert(*document_id) {
                        return Err(error(
                            ErrorKind::InvalidRequest,
                            "duplicate document deletion",
                        ));
                    }
                }
                Operation::ReplaceBlock {
                    document_id,
                    block_id,
                    expected_source,
                    expected_kind,
                    markdown,
                } => {
                    self.require(
                        &proposal.snapshot,
                        D::BlockSource,
                        block_id,
                        *expected_source,
                    )?;
                    let document = self.document_at(&self.head, *document_id)?;
                    let index = document.block_index(*block_id)?;
                    let block = &document.parsed.blocks()[index];
                    if kind_name(block.kind) != expected_kind
                        || block.kind == BlockKind::Document
                        || block.kind == BlockKind::Trivia
                    {
                        return Err(error(
                            ErrorKind::StructureChanged,
                            "expected block kind does not match",
                        ));
                    }
                    let replacement = parse(markdown)?;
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
                        return Err(error(
                            ErrorKind::StructureChanged,
                            "replacement must be exactly one block of the same kind without adjacent trivia",
                        ));
                    }
                    let item = changes.entry(*document_id).or_default();
                    item.edits.push(Edit {
                        range: block.range.clone(),
                        text: markdown.clone(),
                    });
                    item.replace_targets.insert(*block_id);
                }
                Operation::ReplaceSection {
                    document_id,
                    section_id,
                    expected_content,
                    expected_heading_level,
                    markdown,
                } => {
                    self.require(
                        &proposal.snapshot,
                        D::SectionContent,
                        section_id,
                        *expected_content,
                    )?;
                    let doc = self.document_at(&self.head, *document_id)?;
                    let section = &doc.parsed.sections()[doc.section_index(*section_id)?];
                    check_section(markdown, *expected_heading_level)?;
                    let item = changes.entry(*document_id).or_default();
                    item.edits.push(Edit {
                        range: section.range.clone(),
                        text: markdown.clone(),
                    });
                    item.expected_sections.push(SectionShape {
                        at: section.range.start,
                        bytes: markdown.len(),
                        level: *expected_heading_level,
                        parent: section.parent.map(|local| doc.blocks[local].id),
                        old_id: Some(*section_id),
                    });
                }
                Operation::SpliceSource {
                    document_id,
                    expected_document_source,
                    allow_document_restructure,
                    splices,
                } => {
                    self.require(
                        &proposal.snapshot,
                        D::DocumentSource,
                        document_id,
                        *expected_document_source,
                    )?;
                    if splices.is_empty() || splices.len() > 128 {
                        return Err(error(
                            ErrorKind::ResourceExhausted,
                            "source splice count out of bounds",
                        ));
                    }
                    let source = self.document_at(&self.head, *document_id)?.parsed.source();
                    let item = changes.entry(*document_id).or_default();
                    item.allow_restructure |= *allow_document_restructure;
                    for splice in splices {
                        check_range(source, splice.start..splice.end)?;
                        item.edits.push(Edit {
                            range: splice.start..splice.end,
                            text: splice.markdown.clone(),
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
                    let target = parent_section_id
                        .map_or_else(|| document_id.to_string(), |id| id.to_string());
                    self.require(
                        &proposal.snapshot,
                        D::ScopeMembership,
                        target,
                        *expected_membership,
                    )?;
                    let doc = self.document_at(&self.head, *document_id)?;
                    let at = insertion_point(doc, *parent_section_id, *before_section_id)?;
                    let level = parse_section_level(markdown)?;
                    check_destination(doc, *parent_section_id, level)?;
                    let item = changes.entry(*document_id).or_default();
                    item.edits.push(Edit {
                        range: at..at,
                        text: markdown.clone(),
                    });
                    item.expected_sections.push(SectionShape {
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
                    self.require(
                        &proposal.snapshot,
                        D::SectionContent,
                        section_id,
                        *expected_content,
                    )?;
                    self.require(
                        &proposal.snapshot,
                        D::BlockPlacement,
                        section_id,
                        *expected_placement,
                    )?;
                    let doc = self.document_at(&self.head, *document_id)?;
                    let section = &doc.parsed.sections()[doc.section_index(*section_id)?];
                    changes.entry(*document_id).or_default().edits.push(Edit {
                        range: section.range.clone(),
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
                    self.require(
                        &proposal.snapshot,
                        D::SectionContent,
                        section_id,
                        *expected_content,
                    )?;
                    self.require(
                        &proposal.snapshot,
                        D::BlockPlacement,
                        section_id,
                        *expected_placement,
                    )?;
                    let target = parent_section_id
                        .map_or_else(|| document_id.to_string(), |id| id.to_string());
                    self.require(
                        &proposal.snapshot,
                        D::ScopeMembership,
                        target,
                        *expected_membership,
                    )?;
                    let doc = self.document_at(&self.head, *document_id)?;
                    let section = &doc.parsed.sections()[doc.section_index(*section_id)?];
                    let at = insertion_point(doc, *parent_section_id, *before_section_id)?;
                    check_destination(doc, *parent_section_id, section.level)?;
                    if at >= section.range.start && at < section.range.end {
                        return Err(error(
                            ErrorKind::StructureChanged,
                            "cannot move section into itself or descendants",
                        ));
                    }
                    if at == section.range.end {
                        let current_parent = section.parent.map(|local| doc.blocks[local].id);
                        if current_parent == *parent_section_id {
                            continue;
                        }
                        return Err(error(
                            ErrorKind::StructureChanged,
                            "unchanged source position cannot implement the requested section reparenting",
                        ));
                    }
                    let item = changes.entry(*document_id).or_default();
                    item.edits.push(Edit {
                        range: section.range.clone(),
                        text: String::new(),
                    });
                    item.edits.push(Edit {
                        range: at..at,
                        text: doc.parsed.source()[section.range.clone()].to_owned(),
                    });
                    item.moves.push((section.range.clone(), at));
                    item.expected_sections.push(SectionShape {
                        at,
                        bytes: section.range.len(),
                        level: section.level,
                        parent: *parent_section_id,
                        old_id: Some(*section_id),
                    });
                }
            }
        }
        for id in &deletes {
            if changes.contains_key(id) || renames.contains_key(id) {
                return Err(error(
                    ErrorKind::InvalidRequest,
                    "document deletion overlaps another operation",
                ));
            }
        }
        if changes.keys().any(|id| renames.contains_key(id)) {
            return Err(error(
                ErrorKind::InvalidRequest,
                "reference model conservatively rejects simultaneous rename and source edits",
            ));
        }
        let mut destinations: BTreeSet<String> = BTreeSet::new();
        for path in renames
            .values()
            .map(|p| p.as_str())
            .chain(creates.iter().map(|(p, _)| p.as_str()))
        {
            if !destinations.insert(path.to_owned()) {
                return Err(error(
                    ErrorKind::WriteConflict,
                    "duplicate destination path",
                ));
            }
        }
        for (key, expected) in &proposal.reads {
            if self.revision_for(&self.head, key) != Some(*expected) {
                return Err(error(
                    ErrorKind::StaleRead,
                    format!("observed dependency changed: {:?} {}", key.kind, key.target),
                ));
            }
        }
        let revision = self.next_revision()?;
        let mut state = (*self.head).clone();
        let mut changed = BTreeSet::new();
        let mut created = Vec::new();
        for (id, mut mutations) in changes {
            let old = self.document_at(&self.head, id)?.clone();
            normalize_edits(&mut mutations.edits, old.parsed.source())?;
            let source = apply_edits(old.parsed.source(), &mutations.edits);
            self.check_size(source.len())?;
            if source == old.parsed.source() {
                continue;
            }
            let parsed = parse(&source)?;
            if !mutations.allow_restructure {
                check_unaffected_structure(&old, &parsed, &mutations.edits, &mutations.moves)?;
            }
            let next =
                self.reidentify(&old, parsed, &mutations, revision, &mut state.tombstones)?;
            for target in &mutations.replace_targets {
                if !next.blocks.iter().any(|block| block.id == *target) {
                    return Err(error(
                        ErrorKind::StructureChanged,
                        "replacement no longer identifies the declared block in its surrounding context",
                    ));
                }
            }
            for shape in &mutations.expected_sections {
                let start = insertion_after_shift(shape.at, &mutations.edits);
                let section = next
                    .parsed
                    .sections()
                    .iter()
                    .find(|s| s.range.start == start && s.level == shape.level)
                    .ok_or_else(|| {
                        error(
                            ErrorKind::StructureChanged,
                            "section insertion/replacement did not preserve intended outline shape",
                        )
                    })?;
                let parent = section.parent.map(|local| next.blocks[local].id);
                if parent != shape.parent || section.range.end != start + shape.bytes {
                    return Err(error(
                        ErrorKind::StructureChanged,
                        "section has an unintended parent or absorbs source outside its declared region",
                    ));
                }
            }
            if !mutations.allow_restructure {
                for before in old.parsed.sections() {
                    let id = old.blocks[before.heading].id;
                    let explicitly_affected = mutations.edits.iter().any(|edit| {
                        edit.range.start <= before.range.start
                            && edit.range.end > before.range.start
                    }) || mutations
                        .expected_sections
                        .iter()
                        .any(|shape| shape.old_id == Some(id));
                    if !explicitly_affected {
                        let after = next
                            .parsed
                            .sections()
                            .iter()
                            .find(|section| next.blocks[section.heading].id == id)
                            .ok_or_else(|| {
                                error(
                                    ErrorKind::StructureChanged,
                                    "untouched outline heading disappeared",
                                )
                            })?;
                        if before.parent.map(|local| old.blocks[local].id)
                            != after.parent.map(|local| next.blocks[local].id)
                        {
                            return Err(error(
                                ErrorKind::StructureChanged,
                                "edit changed the parent of an untouched outline section",
                            ));
                        }
                    }
                }
            }
            state.documents.insert(id, Arc::new(next));
            changed.insert(id);
        }
        for (id, path) in renames {
            let doc = state
                .documents
                .get_mut(&id)
                .ok_or_else(|| error(ErrorKind::TargetDeleted, "rename target missing"))?;
            if doc.path == path {
                continue;
            }
            let mut next = (**doc).clone();
            next.path = path;
            next.path_revision = revision;
            *doc = Arc::new(next);
            state.catalog_revision = revision;
            changed.insert(id);
        }
        for id in deletes {
            if let Some(old) = state.documents.remove(&id) {
                state
                    .tombstones
                    .extend(old.blocks.iter().map(|block| block.id));
                state.deleted_documents.insert(id);
                state.catalog_revision = revision;
                changed.insert(id);
            }
        }
        for (path, source) in creates {
            let id = DocumentId::from_uuid(self.ids.next_uuid())?;
            let doc = self.make_document(id, path, &source, revision)?;
            state.documents.insert(id, Arc::new(doc));
            state.catalog_revision = revision;
            changed.insert(id);
            created.push(id);
        }
        if changed.is_empty() {
            return Ok(CommitOutcome {
                status: CommitStatus::NoChange,
                transaction_id: None,
                sequence: state.sequence,
                changed_documents: Vec::new(),
                created_documents: Vec::new(),
                replayed: false,
                durable: false,
            });
        }
        state.sequence = revision.sequence();
        let transaction_id = TransactionId::from_uuid(self.ids.next_uuid())?;
        self.head = Arc::new(state);
        Ok(CommitOutcome {
            status: CommitStatus::Accepted,
            transaction_id: Some(transaction_id),
            sequence: revision.sequence(),
            changed_documents: changed.into_iter().collect(),
            created_documents: created,
            replayed: false,
            durable: false,
        })
    }

    fn reidentify(
        &mut self,
        old: &Document,
        parsed: ParsedDocument,
        changes: &Changes,
        revision: Revision,
        tombstones: &mut BTreeSet<BlockId>,
    ) -> Result<Document> {
        let mut blocks = Vec::with_capacity(parsed.blocks().len());
        let mut used = BTreeSet::new();
        for node in parsed.blocks() {
            let explicit_section = changes.expected_sections.iter().find(|shape| {
                shape.old_id.is_some()
                    && insertion_after_shift(shape.at, &changes.edits) == node.range.start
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
                    if explicit_section.and_then(|shape| shape.old_id)
                        == Some(old.blocks[*index].id)
                    {
                        return true;
                    }
                    if before.kind == BlockKind::Document && node.kind == BlockKind::Document {
                        return true;
                    }
                    mapped_range(
                        &before.range,
                        &changes.edits,
                        &changes.moves,
                        changes.replace_targets.contains(&old.blocks[*index].id),
                    ) == Some(node.range.clone())
                });
            if let Some((index, before)) = matched {
                used.insert(index);
                let identity = &old.blocks[index];
                let same_bytes = old.parsed.source()[before.range.clone()]
                    == parsed.source()[node.range.clone()];
                blocks.push(IdentifiedBlock {
                    id: identity.id,
                    source_revision: if same_bytes {
                        identity.source_revision
                    } else {
                        revision
                    },
                    placement_revision: identity.placement_revision,
                });
            } else {
                blocks.push(IdentifiedBlock {
                    id: BlockId::from_uuid(self.ids.next_uuid())?,
                    source_revision: revision,
                    placement_revision: revision,
                });
            }
        }
        for (index, block) in old.blocks.iter().enumerate() {
            if !used.contains(&index) {
                tombstones.insert(block.id);
            }
        }
        // Placement includes parent/neighbors and exact adjacent gap bytes, not global offsets.
        for index in 0..blocks.len() {
            if let Some(old_index) = old
                .blocks
                .iter()
                .position(|block| block.id == blocks[index].id)
                && placement_signature(&parsed, &blocks, index)
                    != placement_signature(&old.parsed, &old.blocks, old_index)
            {
                blocks[index].placement_revision = revision;
            }
        }
        let old_membership = document_membership(&old.parsed, &old.blocks);
        let new_membership = document_membership(&parsed, &blocks);
        let mut sections = Vec::with_capacity(parsed.sections().len());
        for section in parsed.sections() {
            let id = blocks[section.heading].id;
            if let Ok(index) = old.section_index(id) {
                let before = &old.parsed.sections()[index];
                let same_content = old.parsed.source()[before.range.clone()]
                    == parsed.source()[section.range.clone()]
                    && before.level == section.level
                    && before.parent.map(|local| old.blocks[local].id)
                        == section.parent.map(|local| blocks[local].id);
                let same_membership = outline_membership(&old.parsed, &old.blocks, id)
                    == outline_membership(&parsed, &blocks, id);
                sections.push(IdentifiedSection {
                    content_revision: if same_content {
                        old.sections[index].content_revision
                    } else {
                        revision
                    },
                    membership_revision: if same_membership {
                        old.sections[index].membership_revision
                    } else {
                        revision
                    },
                });
            } else {
                sections.push(IdentifiedSection {
                    content_revision: revision,
                    membership_revision: revision,
                });
            }
        }
        let references_unchanged = reference_signature(&old.parsed) == reference_signature(&parsed);
        Ok(Document {
            id: old.id,
            path: old.path.clone(),
            parsed,
            source_revision: revision,
            path_revision: old.path_revision,
            references_revision: if references_unchanged {
                old.references_revision
            } else {
                revision
            },
            membership_revision: if old_membership == new_membership {
                old.membership_revision
            } else {
                revision
            },
            blocks,
            sections,
        })
    }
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
    ids: &[IdentifiedBlock],
) -> Vec<(BlockId, Option<BlockId>, u8)> {
    parsed
        .sections()
        .iter()
        .map(|section| {
            (
                ids[section.heading].id,
                section.parent.map(|local| ids[local].id),
                section.level,
            )
        })
        .collect()
}

/// Direct child sections of `parent`, in order.
fn outline_membership(
    parsed: &ParsedDocument,
    ids: &[IdentifiedBlock],
    parent: BlockId,
) -> Vec<BlockId> {
    parsed
        .sections()
        .iter()
        .filter(|section| section.parent.map(|local| ids[local].id) == Some(parent))
        .map(|section| ids[section.heading].id)
        .collect()
}

fn placement_signature(
    parsed: &ParsedDocument,
    ids: &[IdentifiedBlock],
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
        block.parent.map(|id| ids[id].id),
        previous.map(|node| ids[node.id].id),
        next.map(|node| ids[node.id].id),
        parsed.source()[left..block.range.start].to_owned(),
        parsed.source()[block.range.end..right].to_owned(),
    )
}

fn check_range(source: &str, range: Range<usize>) -> Result<()> {
    if range.start > range.end
        || range.end > source.len()
        || !source.is_char_boundary(range.start)
        || !source.is_char_boundary(range.end)
    {
        return Err(error(ErrorKind::InvalidRange, "invalid UTF-8 byte range"));
    }
    for offset in [range.start, range.end] {
        if offset > 0
            && offset < source.len()
            && source.as_bytes()[offset - 1] == b'\r'
            && source.as_bytes()[offset] == b'\n'
        {
            return Err(error(ErrorKind::InvalidRange, "range splits CRLF"));
        }
    }
    Ok(())
}

fn normalize_edits(edits: &mut [Edit], source: &str) -> Result<()> {
    edits.sort_by_key(|edit| (edit.range.start, edit.range.end));
    for edit in edits.iter() {
        check_range(source, edit.range.clone())?;
    }
    for pair in edits.windows(2) {
        if pair[1].range.start < pair[0].range.end || pair[1].range.start == pair[0].range.start {
            return Err(error(
                ErrorKind::InvalidRange,
                "transaction source regions overlap",
            ));
        }
    }
    Ok(())
}

fn apply_edits(source: &str, edits: &[Edit]) -> String {
    let mut result = String::new();
    let mut previous = 0;
    for edit in edits {
        result.push_str(&source[previous..edit.range.start]);
        result.push_str(&edit.text);
        previous = edit.range.end;
    }
    result.push_str(&source[previous..]);
    result
}

fn shifted(position: usize, delta: i128) -> Option<usize> {
    usize::try_from(position as i128 + delta).ok()
}

fn insertion_after_shift(position: usize, edits: &[Edit]) -> usize {
    let delta: i128 = edits
        .iter()
        .filter(|edit| edit.range.start < position && edit.range.end <= position)
        .map(|edit| edit.text.len() as i128 - (edit.range.end - edit.range.start) as i128)
        .sum();
    shifted(position, delta).unwrap_or(position)
}

fn mapped_range(
    range: &Range<usize>,
    edits: &[Edit],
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
        .find(|edit| edit.range == *range && !edit.range.is_empty())
    {
        if explicit {
            let start = insertion_after_shift(range.start, edits);
            return Some(start..start + edit.text.len());
        }
        return None;
    }
    // Intersecting boundaries cannot identify an unchanged object reliably.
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

fn check_unaffected_structure(
    old: &Document,
    parsed: &ParsedDocument,
    edits: &[Edit],
    moves: &[(Range<usize>, usize)],
) -> Result<()> {
    for block in old
        .parsed
        .blocks()
        .iter()
        .filter(|node| node.kind != BlockKind::Document)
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
            return Err(error(
                ErrorKind::StructureChanged,
                "edit changed interpretation of an untouched block",
            ));
        }
    }
    Ok(())
}

fn parse_section_level(source: &str) -> Result<u8> {
    let parsed = parse(source)?;
    let roots: Vec<_> = parsed
        .sections()
        .iter()
        .filter(|section| section.parent.is_none())
        .collect();
    if roots.len() != 1 || roots[0].range.start != 0 || roots[0].range.end != source.len() {
        return Err(error(
            ErrorKind::StructureChanged,
            "section replacement requires one root heading covering all source",
        ));
    }
    Ok(roots[0].level)
}

fn check_section(source: &str, level: u8) -> Result<()> {
    if !(1..=6).contains(&level) || parse_section_level(source)? != level {
        return Err(error(
            ErrorKind::StructureChanged,
            "unexpected section heading level",
        ));
    }
    Ok(())
}

fn check_destination(doc: &Document, parent: Option<BlockId>, level: u8) -> Result<()> {
    if let Some(parent) = parent {
        let index = doc.section_index(parent)?;
        if level <= doc.parsed.sections()[index].level {
            return Err(error(
                ErrorKind::StructureChanged,
                "inserted heading must be deeper than destination parent",
            ));
        }
    }
    Ok(())
}

fn insertion_point(
    doc: &Document,
    parent: Option<BlockId>,
    before: Option<BlockId>,
) -> Result<usize> {
    if let Some(parent) = parent {
        doc.section_index(parent)?;
    }
    if let Some(before) = before {
        let section = &doc.parsed.sections()[doc.section_index(before)?];
        if section.parent.map(|local| doc.blocks[local].id) != parent {
            return Err(error(
                ErrorKind::StructureChanged,
                "before section is not a child of destination parent",
            ));
        }
        return Ok(section.range.start);
    }
    if let Some(parent) = parent {
        return Ok(doc.parsed.sections()[doc.section_index(parent)?].range.end);
    }
    Ok(doc.parsed.source().len())
}
