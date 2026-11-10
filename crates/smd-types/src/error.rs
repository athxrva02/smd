use serde::{Deserialize, Serialize};
use std::fmt;

/// Stable application error categories. Detail strings are diagnostic, not API keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorKind {
    StaleRead,
    WriteConflict,
    StructureChanged,
    AmbiguousTarget,
    TargetDeleted,
    ContextExpired,
    SnapshotExpired,
    ContextBusy,
    ResyncRequired,
    IndexNotReady,
    PreparationRetry,
    Busy,
    ResourceExhausted,
    ProjectionBlocked,
    IdempotencyMismatch,
    IdempotencyExpired,
    ProposalExpired,
    InvalidRange,
    UnsupportedEncoding,
    StoreUnavailable,
    RecoveryRequired,
    UnsupportedVersion,
    UnsupportedOperation,
    InvalidPath,
    Unauthorized,
    InvalidRequest,
    InvalidIdentity,
    InvalidRevision,
    SequenceExhausted,
}

impl ErrorKind {
    /// Whether an unchanged request can reasonably be retried without rebasing.
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::ContextBusy
                | Self::IndexNotReady
                | Self::PreparationRetry
                | Self::Busy
                | Self::ResourceExhausted
                | Self::StoreUnavailable
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmdError {
    pub kind: ErrorKind,
    pub message: String,
}

impl SmdError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl fmt::Display for SmdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for SmdError {}

pub type Result<T> = std::result::Result<T, SmdError>;
