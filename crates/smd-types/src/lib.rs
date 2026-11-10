//! Shared, validated primitives for the SMD 0.1 contract.
//!
//! Validation here is lexical. Filesystem containment, symlink traversal and
//! case-collision checks belong to the authority's filesystem boundary.

mod coordinates;
mod error;
mod identity;
mod limits;
mod path;
mod revision;

pub use coordinates::{LineColumn, SourceRange};
pub use error::{ErrorKind, Result, SmdError};
pub use identity::{BlockId, ContextId, DocumentId, ProposalId, TransactionId, WorkspaceId};
pub use limits::{Dialect, Limits};
pub use path::RelativePath;
pub use revision::{Epoch, Revision, Sequence, Snapshot};
