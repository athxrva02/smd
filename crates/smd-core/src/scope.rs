//! Engine-issued scope handles, dependency keys, and frozen read sets (SMD-0.1 §5, PROTOCOL.md §10).

use crate::operation::DependencyKind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use smd_types::{
    BlockId, DocumentId, ErrorKind, RelativePath, Result, Revision, SmdError, Snapshot, WorkspaceId,
};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

const SCOPE_DOMAIN: &[u8] = b"SMDSCP\0";

/// Deterministic selector bound to an engine-issued `scope_` handle.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ScopeSelector {
    Workspace,
    Document {
        document_id: DocumentId,
    },
    Section {
        document_id: DocumentId,
        section_id: BlockId,
    },
    PathPrefix {
        prefix: RelativePath,
    },
}

/// Opaque engine-issued `scope_<32-hex>` handle bound deterministically to a
/// workspace and selector.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScopeHandle(String);

impl ScopeHandle {
    pub fn derive(workspace_id: WorkspaceId, selector: &ScopeSelector) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(SCOPE_DOMAIN);
        hasher.update(workspace_id.as_uuid().as_bytes());
        match selector {
            ScopeSelector::Workspace => hasher.update([0u8]),
            ScopeSelector::Document { document_id } => {
                hasher.update([1u8]);
                hasher.update(document_id.as_uuid().as_bytes());
            }
            ScopeSelector::Section {
                document_id,
                section_id,
            } => {
                hasher.update([2u8]);
                hasher.update(document_id.as_uuid().as_bytes());
                hasher.update(section_id.as_uuid().as_bytes());
            }
            ScopeSelector::PathPrefix { prefix } => {
                hasher.update([3u8]);
                let bytes = prefix.as_str().as_bytes();
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
        }
        let digest = hasher.finalize();
        let mut out = String::with_capacity(6 + 32);
        out.push_str("scope_");
        for byte in &digest[..16] {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
        }
        Self(out)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ScopeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ScopeHandle {
    type Err = SmdError;

    fn from_str(value: &str) -> Result<Self> {
        let hex = value.strip_prefix("scope_").ok_or_else(|| {
            SmdError::new(
                ErrorKind::InvalidIdentity,
                "scope handle must start with scope_",
            )
        })?;
        if hex.len() != 32 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(SmdError::new(
                ErrorKind::InvalidIdentity,
                "scope handle must be scope_ followed by 32 lowercase hex digits",
            ));
        }
        Ok(Self(value.to_string()))
    }
}

impl Serialize for ScopeHandle {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ScopeHandle {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Engine-issued scope descriptor returned for outline, listing, or search guards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeDescriptor {
    pub handle: ScopeHandle,
    pub selector: ScopeSelector,
    pub membership_revision: Revision,
    pub content_revision: Revision,
}

/// Canonical ordered key identifying one observed dependency in a context read set.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DependencyKey {
    pub kind: DependencyKind,
    pub target_id: String,
}

impl DependencyKey {
    pub fn new(kind: DependencyKind, target_id: impl Into<String>) -> Self {
        Self {
            kind,
            target_id: target_id.into(),
        }
    }
}

/// Immutable snapshot of a context's observed dependencies captured at `propose` time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenReadSet {
    pub generation: u64,
    pub snapshot: Snapshot,
    pub dependencies: Vec<(DependencyKey, Revision)>,
}

impl FrozenReadSet {
    pub fn from_map(
        generation: u64,
        snapshot: Snapshot,
        map: &BTreeMap<DependencyKey, Revision>,
    ) -> Self {
        Self {
            generation,
            snapshot,
            dependencies: map.iter().map(|(k, &v)| (k.clone(), v)).collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.dependencies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dependencies.is_empty()
    }

    pub fn get(&self, kind: DependencyKind, target_id: &str) -> Option<Revision> {
        self.dependencies
            .iter()
            .find(|(k, _)| k.kind == kind && k.target_id == target_id)
            .map(|(_, r)| *r)
    }
}
