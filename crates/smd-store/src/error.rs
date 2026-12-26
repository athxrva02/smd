use crate::fault::Failpoint;
use smd_text::objects::ObjectError;
use smd_types::{ErrorKind, SmdError};
use std::fmt;

pub type StoreResult<T> = std::result::Result<T, StoreError>;

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Object(ObjectError),
    Types(SmdError),
    Serialization(serde_json::Error),
    UnsupportedVersion(String),
    Configuration(String),
    Corrupt(String),
    Migration(String),
    Conflict(String),
    NotFound(String),
    InvalidTicket(String),
    TicketExpired,
    IdempotencyMismatch,
    ProposalExpired,
    LimitExceeded(String),
    FaultInjected(Failpoint),
}

impl StoreError {
    /// Map storage errors to the normative SMD 0.1 protocol error category.
    pub fn error_kind(&self) -> ErrorKind {
        match self {
            Self::Io(_) | Self::Sqlite(_) | Self::FaultInjected(_) => ErrorKind::StoreUnavailable,
            Self::Object(_) | Self::Corrupt(_) | Self::Migration(_) | Self::Configuration(_) => {
                ErrorKind::RecoveryRequired
            }
            Self::Types(err) => err.kind,
            Self::Serialization(_) => ErrorKind::InvalidRequest,
            Self::UnsupportedVersion(_) => ErrorKind::UnsupportedVersion,
            Self::Conflict(_) => ErrorKind::WriteConflict,
            Self::NotFound(_) => ErrorKind::TargetDeleted,
            Self::InvalidTicket(_) => ErrorKind::Unauthorized,
            Self::TicketExpired => ErrorKind::IdempotencyExpired,
            Self::IdempotencyMismatch => ErrorKind::IdempotencyMismatch,
            Self::ProposalExpired => ErrorKind::ProposalExpired,
            Self::LimitExceeded(_) => ErrorKind::ResourceExhausted,
        }
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "database file: {e}"),
            Self::Sqlite(e) => write!(f, "SQLite: {e}"),
            Self::Object(e) => write!(f, "source object: {e}"),
            Self::Types(e) => write!(f, "{e}"),
            Self::Serialization(e) => write!(f, "JSON serialization: {e}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported version: {v}"),
            Self::Configuration(e) => write!(f, "SQLite configuration: {e}"),
            Self::Corrupt(e) => write!(f, "store integrity violation: {e}"),
            Self::Migration(e) => write!(f, "store migration failure: {e}"),
            Self::Conflict(e) => write!(f, "store conflict: {e}"),
            Self::NotFound(e) => write!(f, "not found: {e}"),
            Self::InvalidTicket(e) => write!(f, "invalid ticket: {e}"),
            Self::TicketExpired => write!(f, "ticket expired without a retained outcome"),
            Self::IdempotencyMismatch => {
                write!(f, "ticket reused with a different semantic request digest")
            }
            Self::ProposalExpired => write!(f, "proposal has expired"),
            Self::LimitExceeded(e) => write!(f, "store limit exceeded: {e}"),
            Self::FaultInjected(fp) => write!(f, "injected storage fault at {fp:?}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

impl From<ObjectError> for StoreError {
    fn from(value: ObjectError) -> Self {
        Self::Object(value)
    }
}

impl From<SmdError> for StoreError {
    fn from(value: SmdError) -> Self {
        Self::Types(value)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialization(value)
    }
}
