use crate::{ErrorKind, Result, SmdError};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Dialect {
    #[default]
    #[serde(rename = "commonmark-0.31.2")]
    CommonMark,
    #[serde(rename = "smd-gfm/0.1")]
    Gfm,
}

/// Admission limits from the draft. A daemon may advertise lower tested limits.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub document_bytes: usize,
    pub request_bytes: usize,
    pub proposal_changed_bytes: usize,
    pub response_source_bytes: usize,
    pub operations_per_transaction: usize,
    pub documents_per_transaction: usize,
    pub dependencies_per_context: usize,
    pub contexts_per_workspace: usize,
    pub contexts_per_principal: usize,
    pub queued_commits: usize,
    pub queued_request_bytes: usize,
    pub memory_bytes: usize,
    pub context_lease_ms: u64,
    pub context_lifetime_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            document_bytes: 100 * 1024 * 1024,
            request_bytes: 8 * 1024 * 1024,
            proposal_changed_bytes: 4 * 1024 * 1024,
            response_source_bytes: 1024 * 1024,
            operations_per_transaction: 128,
            documents_per_transaction: 32,
            dependencies_per_context: 4096,
            contexts_per_workspace: 256,
            contexts_per_principal: 8,
            queued_commits: 1024,
            queued_request_bytes: 64 * 1024 * 1024,
            memory_bytes: 512 * 1024 * 1024,
            context_lease_ms: 60_000,
            context_lifetime_ms: 600_000,
        }
    }
}

impl Limits {
    /// Reject nonsensical admission configurations. This does not certify capacity.
    pub fn validate(&self) -> Result<()> {
        let counts = [
            self.document_bytes,
            self.request_bytes,
            self.proposal_changed_bytes,
            self.response_source_bytes,
            self.operations_per_transaction,
            self.documents_per_transaction,
            self.dependencies_per_context,
            self.contexts_per_workspace,
            self.contexts_per_principal,
            self.queued_commits,
            self.queued_request_bytes,
            self.memory_bytes,
        ];
        if counts.contains(&0)
            || self.context_lease_ms == 0
            || self.context_lifetime_ms < self.context_lease_ms
            || self.contexts_per_principal > self.contexts_per_workspace
        {
            return Err(SmdError::new(
                ErrorKind::InvalidRequest,
                "invalid zero, context lifetime, or per-principal limits",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn default_limits_and_profiles_match_contract() {
        Limits::default().validate().unwrap();
        assert_eq!(
            serde_json::to_string(&Dialect::CommonMark).unwrap(),
            "\"commonmark-0.31.2\""
        );
        assert!(serde_json::from_str::<Dialect>("\"markdown\"").is_err());
        let limits = Limits {
            contexts_per_workspace: 1,
            ..Limits::default()
        };
        assert!(limits.validate().is_err());
    }
}
