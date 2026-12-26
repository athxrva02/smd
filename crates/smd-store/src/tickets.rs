//! Authenticated proposal and commit tickets (protocol §§4–5).
//!
//! Tickets bind version, kind (separate namespaces for proposal vs commit),
//! workspace ID, epoch, principal, target subject ID (context ID or proposal ID),
//! random idempotency nonce, issuance time, expiry time, and an HMAC-SHA-256 tag.

use crate::crypto::{
    DOMAIN_TICKET, TicketSecret, base64url_decode, base64url_encode, constant_time_eq, hmac_sha256,
};
use crate::error::{StoreError, StoreResult};
use serde::{Deserialize, Serialize};
use smd_types::{ContextId, Epoch, ProposalId, WorkspaceId};
use uuid::Uuid;

pub const TICKET_VERSION: u16 = 1;
pub const MAX_PRINCIPAL_BYTES: usize = 256;
const TICKET_PREFIX: &str = "smdt1.";
const FIXED_PAYLOAD_BYTES: usize = 2 + 1 + 16 + 16 + 16 + 16 + 8 + 8 + 2; // 85 bytes

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum TicketKind {
    Proposal = 1,
    Commit = 2,
}

impl TicketKind {
    pub fn from_u8(value: u8) -> StoreResult<Self> {
        match value {
            1 => Ok(Self::Proposal),
            2 => Ok(Self::Commit),
            _ => Err(StoreError::InvalidTicket(format!(
                "unknown ticket kind {value}"
            ))),
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketClaims {
    pub version: u16,
    pub kind: TicketKind,
    pub workspace_id: WorkspaceId,
    pub epoch: Epoch,
    pub principal: String,
    pub subject_id: [u8; 16],
    pub nonce: [u8; 16],
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

impl TicketClaims {
    pub fn context_id(&self) -> StoreResult<ContextId> {
        if self.kind != TicketKind::Proposal {
            return Err(StoreError::InvalidTicket(
                "expected proposal ticket for context ID".into(),
            ));
        }
        Ok(ContextId::from_uuid(Uuid::from_bytes(self.subject_id))?)
    }

    pub fn proposal_id(&self) -> StoreResult<ProposalId> {
        if self.kind != TicketKind::Commit {
            return Err(StoreError::InvalidTicket(
                "expected commit ticket for proposal ID".into(),
            ));
        }
        Ok(ProposalId::from_uuid(Uuid::from_bytes(self.subject_id))?)
    }

    /// True if the ticket is past its explicit expiry or older than the
    /// advertised attempt-retention watermark.
    pub const fn is_expired(&self, effective_now_ms: u64, retention_watermark_ms: u64) -> bool {
        effective_now_ms > self.expires_at_ms || self.issued_at_ms < retention_watermark_ms
    }
}

pub fn validate_principal(principal: &str) -> StoreResult<()> {
    if principal.is_empty()
        || principal.len() > MAX_PRINCIPAL_BYTES
        || principal.bytes().any(|b| b.is_ascii_control())
    {
        return Err(StoreError::InvalidTicket(
            "principal must be 1..=256 non-control UTF-8 bytes".into(),
        ));
    }
    Ok(())
}

fn encode_payload(claims: &TicketClaims) -> StoreResult<Vec<u8>> {
    validate_principal(&claims.principal)?;
    if claims.version != TICKET_VERSION {
        return Err(StoreError::UnsupportedVersion(format!(
            "ticket version {}",
            claims.version
        )));
    }
    if claims.expires_at_ms < claims.issued_at_ms {
        return Err(StoreError::InvalidTicket(
            "ticket expiry precedes issuance time".into(),
        ));
    }
    let principal_bytes = claims.principal.as_bytes();
    let mut out = Vec::with_capacity(FIXED_PAYLOAD_BYTES + principal_bytes.len());
    out.extend_from_slice(&claims.version.to_le_bytes());
    out.push(claims.kind.as_u8());
    out.extend_from_slice(claims.workspace_id.as_uuid().as_bytes());
    out.extend_from_slice(claims.epoch.as_uuid().as_bytes());
    out.extend_from_slice(&claims.subject_id);
    out.extend_from_slice(&claims.nonce);
    out.extend_from_slice(&claims.issued_at_ms.to_le_bytes());
    out.extend_from_slice(&claims.expires_at_ms.to_le_bytes());
    out.extend_from_slice(&(principal_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(principal_bytes);
    Ok(out)
}

fn decode_payload(bytes: &[u8]) -> StoreResult<TicketClaims> {
    if bytes.len() < FIXED_PAYLOAD_BYTES {
        return Err(StoreError::InvalidTicket("ticket payload truncated".into()));
    }
    let version = u16::from_le_bytes(bytes[0..2].try_into().unwrap());
    if version != TICKET_VERSION {
        return Err(StoreError::UnsupportedVersion(format!(
            "ticket version {version}"
        )));
    }
    let kind = TicketKind::from_u8(bytes[2])?;
    let ws_uuid = Uuid::from_bytes(bytes[3..19].try_into().unwrap());
    let workspace_id = WorkspaceId::from_uuid(ws_uuid)
        .map_err(|_| StoreError::InvalidTicket("invalid workspace ID in ticket".into()))?;
    let epoch_uuid = Uuid::from_bytes(bytes[19..35].try_into().unwrap());
    let epoch = Epoch::from_uuid(epoch_uuid)
        .map_err(|_| StoreError::InvalidTicket("invalid epoch in ticket".into()))?;
    let subject_id: [u8; 16] = bytes[35..51].try_into().unwrap();
    let nonce: [u8; 16] = bytes[51..67].try_into().unwrap();
    let issued_at_ms = u64::from_le_bytes(bytes[67..75].try_into().unwrap());
    let expires_at_ms = u64::from_le_bytes(bytes[75..83].try_into().unwrap());
    let principal_len = u16::from_le_bytes(bytes[83..85].try_into().unwrap()) as usize;
    if bytes.len() != FIXED_PAYLOAD_BYTES + principal_len {
        return Err(StoreError::InvalidTicket(
            "ticket principal length mismatch".into(),
        ));
    }
    let principal = std::str::from_utf8(&bytes[85..])
        .map_err(|_| StoreError::InvalidTicket("ticket principal is not UTF-8".into()))?
        .to_string();
    validate_principal(&principal)?;
    if expires_at_ms < issued_at_ms {
        return Err(StoreError::InvalidTicket(
            "ticket expiry precedes issuance time".into(),
        ));
    }
    Ok(TicketClaims {
        version,
        kind,
        workspace_id,
        epoch,
        principal,
        subject_id,
        nonce,
        issued_at_ms,
        expires_at_ms,
    })
}

fn compute_tag(secret: &TicketSecret, payload: &[u8]) -> [u8; 32] {
    let mut mac_input = Vec::with_capacity(DOMAIN_TICKET.len() + payload.len());
    mac_input.extend_from_slice(DOMAIN_TICKET);
    mac_input.extend_from_slice(payload);
    hmac_sha256(secret.as_bytes(), &mac_input)
}

/// Encode and HMAC-SHA-256 sign a ticket.
pub fn issue_ticket(claims: &TicketClaims, secret: &TicketSecret) -> StoreResult<String> {
    let payload = encode_payload(claims)?;
    let tag = compute_tag(secret, &payload);
    Ok(format!(
        "{TICKET_PREFIX}{}.{}",
        base64url_encode(&payload),
        base64url_encode(&tag)
    ))
}

/// Authenticate a ticket's signature and binding claims.
///
/// Deliberately does **not** enforce expiry: per protocol §5, callers MUST look
/// up an exact prior outcome in `attempts` first, and only reject expired tickets
/// when no retained outcome exists.
pub fn authenticate_ticket(
    token: &str,
    secret: &TicketSecret,
    expected_kind: TicketKind,
    expected_workspace: WorkspaceId,
    expected_epoch: Epoch,
    expected_principal: &str,
    expected_subject: [u8; 16],
) -> StoreResult<TicketClaims> {
    const MAX_TICKET_LEN: usize = 1024;
    if token.len() > MAX_TICKET_LEN {
        return Err(StoreError::InvalidTicket(
            "ticket exceeds size limit".into(),
        ));
    }
    let rest = token
        .strip_prefix(TICKET_PREFIX)
        .ok_or_else(|| StoreError::InvalidTicket("missing ticket version prefix".into()))?;
    let (payload_b64, tag_b64) = rest
        .split_once('.')
        .ok_or_else(|| StoreError::InvalidTicket("missing ticket signature delimiter".into()))?;
    if tag_b64.contains('.') {
        return Err(StoreError::InvalidTicket(
            "unexpected extra delimiter in ticket".into(),
        ));
    }
    let payload = base64url_decode(payload_b64)?;
    let provided_tag = base64url_decode(tag_b64)?;
    if provided_tag.len() != 32 {
        return Err(StoreError::InvalidTicket(
            "invalid ticket authentication tag length".into(),
        ));
    }
    let expected_tag = compute_tag(secret, &payload);
    if !constant_time_eq(&provided_tag, &expected_tag) {
        return Err(StoreError::InvalidTicket(
            "ticket authentication tag mismatch".into(),
        ));
    }
    let claims = decode_payload(&payload)?;
    if claims.kind != expected_kind {
        return Err(StoreError::InvalidTicket(
            "ticket kind does not match operation namespace".into(),
        ));
    }
    if claims.workspace_id != expected_workspace {
        return Err(StoreError::InvalidTicket(
            "ticket bound to another workspace".into(),
        ));
    }
    if claims.epoch != expected_epoch {
        return Err(StoreError::InvalidTicket(
            "ticket bound to an obsolete workspace epoch".into(),
        ));
    }
    if claims.principal != expected_principal {
        return Err(StoreError::InvalidTicket(
            "ticket principal mismatch".into(),
        ));
    }
    if claims.subject_id != expected_subject {
        return Err(StoreError::InvalidTicket(
            "ticket subject does not match proposal/context".into(),
        ));
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::random_nonce_16;

    #[test]
    fn ticket_roundtrip_and_tamper_rejection() {
        let secret = TicketSecret::generate();
        let ws = WorkspaceId::new();
        let epoch = Epoch::new();
        let proposal = ProposalId::new();
        let claims = TicketClaims {
            version: TICKET_VERSION,
            kind: TicketKind::Commit,
            workspace_id: ws,
            epoch,
            principal: "agent-alpha".into(),
            subject_id: *proposal.as_uuid().as_bytes(),
            nonce: random_nonce_16(),
            issued_at_ms: 1_000,
            expires_at_ms: 61_000,
        };
        let token = issue_ticket(&claims, &secret).unwrap();
        let verified = authenticate_ticket(
            &token,
            &secret,
            TicketKind::Commit,
            ws,
            epoch,
            "agent-alpha",
            *proposal.as_uuid().as_bytes(),
        )
        .unwrap();
        assert_eq!(verified, claims);

        // Wrong kind (namespace separation)
        assert!(
            authenticate_ticket(
                &token,
                &secret,
                TicketKind::Proposal,
                ws,
                epoch,
                "agent-alpha",
                *proposal.as_uuid().as_bytes(),
            )
            .is_err()
        );

        // Wrong secret / epoch / principal / subject
        assert!(
            authenticate_ticket(
                &token,
                &TicketSecret::generate(),
                TicketKind::Commit,
                ws,
                epoch,
                "agent-alpha",
                *proposal.as_uuid().as_bytes(),
            )
            .is_err()
        );
        assert!(
            authenticate_ticket(
                &token,
                &secret,
                TicketKind::Commit,
                ws,
                Epoch::new(),
                "agent-alpha",
                *proposal.as_uuid().as_bytes(),
            )
            .is_err()
        );
        assert!(
            authenticate_ticket(
                &token,
                &secret,
                TicketKind::Commit,
                ws,
                epoch,
                "agent-beta",
                *proposal.as_uuid().as_bytes(),
            )
            .is_err()
        );
        assert!(
            authenticate_ticket(
                &token,
                &secret,
                TicketKind::Commit,
                ws,
                epoch,
                "agent-alpha",
                *ProposalId::new().as_uuid().as_bytes(),
            )
            .is_err()
        );

        // Tampered byte in payload
        let mut tampered = token.into_bytes();
        let idx = 10;
        tampered[idx] = if tampered[idx] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(tampered).unwrap();
        assert!(
            authenticate_ticket(
                &tampered,
                &secret,
                TicketKind::Commit,
                ws,
                epoch,
                "agent-alpha",
                *proposal.as_uuid().as_bytes(),
            )
            .is_err()
        );
    }
}
