//! Strict wire-shaped mutations for the sequential reference implementation.

use serde::{Deserialize, Serialize};
use smd_types::{BlockId, ContextId, Dialect, DocumentId, ProposalId, Revision};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalRequest {
    pub context_id: ContextId,
    pub operations: Vec<Operation>,
    #[serde(default)]
    pub additional_preconditions: Vec<Precondition>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_nonnull"
    )]
    pub parent_proposal_id: Option<ProposalId>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "optional_nonnull"
    )]
    pub proposal_ticket: Option<String>,
}

fn optional_nonnull<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Precondition {
    pub kind: DependencyKind,
    pub target_id: String,
    pub revision: Revision,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum DependencyKind {
    #[serde(rename = "document.source")]
    DocumentSource,
    #[serde(rename = "document.path")]
    DocumentPath,
    #[serde(rename = "document.references")]
    DocumentReferences,
    #[serde(rename = "block.source")]
    BlockSource,
    #[serde(rename = "block.placement")]
    BlockPlacement,
    #[serde(rename = "section.content")]
    SectionContent,
    #[serde(rename = "scope.membership")]
    ScopeMembership,
    #[serde(rename = "scope.content")]
    ScopeContent,
    #[serde(rename = "workspace.catalog")]
    WorkspaceCatalog,
    #[serde(rename = "derived.artifact")]
    DerivedArtifact,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Splice {
    pub start: usize,
    pub end: usize,
    pub markdown: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    ReplaceBlock {
        document_id: DocumentId,
        block_id: BlockId,
        expected_source: Revision,
        #[serde(deserialize_with = "expected_kind")]
        expected_kind: String,
        markdown: String,
    },
    ReplaceSection {
        document_id: DocumentId,
        section_id: BlockId,
        expected_content: Revision,
        expected_heading_level: u8,
        markdown: String,
    },
    SpliceSource {
        document_id: DocumentId,
        expected_document_source: Revision,
        allow_document_restructure: bool,
        splices: Vec<Splice>,
    },
    InsertSection {
        document_id: DocumentId,
        expected_membership: Revision,
        #[serde(deserialize_with = "required_nullable")]
        parent_section_id: Option<BlockId>,
        #[serde(deserialize_with = "required_nullable")]
        before_section_id: Option<BlockId>,
        markdown: String,
    },
    MoveSection {
        document_id: DocumentId,
        section_id: BlockId,
        expected_content: Revision,
        expected_placement: Revision,
        expected_membership: Revision,
        #[serde(deserialize_with = "required_nullable")]
        parent_section_id: Option<BlockId>,
        #[serde(deserialize_with = "required_nullable")]
        before_section_id: Option<BlockId>,
    },
    DeleteSection {
        document_id: DocumentId,
        section_id: BlockId,
        expected_content: Revision,
        expected_placement: Revision,
    },
    CreateDocument {
        path: String,
        expected_catalog: Revision,
        dialect: Dialect,
        markdown: String,
    },
    RenameDocument {
        document_id: DocumentId,
        expected_path: Revision,
        expected_catalog: Revision,
        new_path: String,
    },
    DeleteDocument {
        document_id: DocumentId,
        expected_source: Revision,
        expected_path: Revision,
        expected_catalog: Revision,
    },
}

fn required_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

fn expected_kind<'de, D>(deserializer: D) -> std::result::Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    match value.as_str() {
        "paragraph"
        | "heading"
        | "code_block"
        | "list"
        | "list_item"
        | "quote"
        | "html_block"
        | "thematic_break"
        | "table"
        | "reference_definition"
        | "opaque" => Ok(value),
        _ => Err(serde::de::Error::custom("unknown SMD mutation block kind")),
    }
}

impl Operation {
    pub(crate) fn document_id(&self) -> Option<DocumentId> {
        match self {
            Self::CreateDocument { .. } => None,
            Self::ReplaceBlock { document_id, .. }
            | Self::ReplaceSection { document_id, .. }
            | Self::SpliceSource { document_id, .. }
            | Self::InsertSection { document_id, .. }
            | Self::MoveSection { document_id, .. }
            | Self::DeleteSection { document_id, .. }
            | Self::RenameDocument { document_id, .. }
            | Self::DeleteDocument { document_id, .. } => Some(*document_id),
        }
    }

    pub(crate) fn changed_bytes(&self) -> usize {
        match self {
            Self::ReplaceBlock { markdown, .. }
            | Self::ReplaceSection { markdown, .. }
            | Self::InsertSection { markdown, .. }
            | Self::CreateDocument { markdown, .. } => markdown.len(),
            Self::SpliceSource { splices, .. } => splices.iter().fold(0usize, |sum, splice| {
                sum.saturating_add(splice.markdown.len())
            }),
            _ => 0,
        }
    }
}
