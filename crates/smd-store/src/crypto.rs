//! Cryptographic and deterministic hashing primitives for SMD storage.
//!
//! Uses only the pinned `sha2` and `uuid` workspace crates with zero unsafe code.

use crate::error::{StoreError, StoreResult};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt;
use uuid::Uuid;

pub const DOMAIN_COMMIT_ENVELOPE: &[u8] = b"SMDCNV\0";
pub const DOMAIN_CHECKPOINT: &[u8] = b"SMDCHK\0";
pub const DOMAIN_MIGRATION: &[u8] = b"SMDMIG\0";
pub const DOMAIN_WORKSPACE_ROOT: &[u8] = b"SMDWSP\0";
pub const DOMAIN_TICKET: &[u8] = b"SMDTKT\0";
pub const DOMAIN_PROPOSAL_DIGEST: &[u8] = b"SMDPRP\0";
pub const DOMAIN_REQUEST_DIGEST: &[u8] = b"SMDREQ\0";

/// Workspace ticket signing secret with redacted Debug formatting so secrets
/// cannot accidentally leak into logs or error diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct TicketSecret([u8; 32]);

impl TicketSecret {
    pub fn generate() -> Self {
        Self(random_bytes_32())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for TicketSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TicketSecret([REDACTED])")
    }
}

/// Generate 32 unbiased OS-random bytes by whitening three UUIDv4 values
/// (366 bits of OS CSPRNG entropy) through SHA-256.
pub fn random_bytes_32() -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"SMDRND32\0");
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.finalize().into()
}

/// Generate 16 unbiased OS-random bytes for ticket nonces.
pub fn random_nonce_16() -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(b"SMDRND16\0");
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    let digest = hasher.finalize();
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&digest[..16]);
    nonce
}

/// Domain-separated SHA-256 digest covering `domain || u64_le(data.len()) || data`.
pub fn sha256_domain(domain: &[u8], data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update((data.len() as u64).to_le_bytes());
    hasher.update(data);
    hasher.finalize().into()
}

/// Compute a bounded raw digest, rejecting inputs above `max_bytes` before hashing.
pub fn bounded_raw_digest(domain: &[u8], bytes: &[u8], max_bytes: usize) -> StoreResult<[u8; 32]> {
    if bytes.len() > max_bytes {
        return Err(StoreError::LimitExceeded(format!(
            "payload of {} bytes exceeds maximum {max_bytes}",
            bytes.len()
        )));
    }
    Ok(sha256_domain(domain, bytes))
}

/// RFC 2104 HMAC-SHA-256.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    const BLOCK_SIZE: usize = 64;
    let mut key_block = [0u8; BLOCK_SIZE];
    if key.len() > BLOCK_SIZE {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_digest = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

/// Constant-time byte-slice equality check for MAC verification.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Serialize a `serde_json::Value` into RFC 8785 canonical JSON bytes, enforcing
/// `max_bytes` during output so oversized payloads fail closed before allocation spikes.
pub fn canonical_json_bytes(value: &Value, max_bytes: usize) -> StoreResult<Vec<u8>> {
    let mut out = Vec::new();
    write_canonical_json(value, &mut out, max_bytes, 0)?;
    Ok(out)
}

/// Compute a domain-separated SHA-256 request digest over RFC 8785 canonical JSON,
/// bounded by `max_bytes`.
pub fn bounded_canonical_digest(
    domain: &[u8],
    value: &Value,
    max_bytes: usize,
) -> StoreResult<[u8; 32]> {
    let canonical = canonical_json_bytes(value, max_bytes)?;
    Ok(sha256_domain(domain, &canonical))
}

fn push_bounded(out: &mut Vec<u8>, bytes: &[u8], max_bytes: usize) -> StoreResult<()> {
    if out.len().saturating_add(bytes.len()) > max_bytes {
        return Err(StoreError::LimitExceeded(format!(
            "canonical JSON exceeds maximum {max_bytes} bytes"
        )));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn write_canonical_string(s: &str, out: &mut Vec<u8>, max_bytes: usize) -> StoreResult<()> {
    push_bounded(out, b"\"", max_bytes)?;
    for ch in s.chars() {
        match ch {
            '"' => push_bounded(out, b"\\\"", max_bytes)?,
            '\\' => push_bounded(out, b"\\\\", max_bytes)?,
            '\x08' => push_bounded(out, b"\\b", max_bytes)?,
            '\x0c' => push_bounded(out, b"\\f", max_bytes)?,
            '\n' => push_bounded(out, b"\\n", max_bytes)?,
            '\r' => push_bounded(out, b"\\r", max_bytes)?,
            '\t' => push_bounded(out, b"\\t", max_bytes)?,
            c if (c as u32) < 0x20 => {
                let escaped = format!("\\u{:04x}", c as u32);
                push_bounded(out, escaped.as_bytes(), max_bytes)?;
            }
            c => {
                let mut buf = [0u8; 4];
                let encoded = c.encode_utf8(&mut buf);
                push_bounded(out, encoded.as_bytes(), max_bytes)?;
            }
        }
    }
    push_bounded(out, b"\"", max_bytes)
}

fn cmp_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn write_canonical_json(
    value: &Value,
    out: &mut Vec<u8>,
    max_bytes: usize,
    depth: usize,
) -> StoreResult<()> {
    const MAX_JSON_DEPTH: usize = 128;
    if depth > MAX_JSON_DEPTH {
        return Err(StoreError::LimitExceeded(
            "JSON nesting depth exceeds 128".into(),
        ));
    }
    match value {
        Value::Null => push_bounded(out, b"null", max_bytes),
        Value::Bool(true) => push_bounded(out, b"true", max_bytes),
        Value::Bool(false) => push_bounded(out, b"false", max_bytes),
        Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                push_bounded(out, i.to_string().as_bytes(), max_bytes)
            } else if let Some(u) = num.as_u64() {
                push_bounded(out, u.to_string().as_bytes(), max_bytes)
            } else if let Some(f) = num.as_f64() {
                if !f.is_finite() {
                    return Err(StoreError::Corrupt(
                        "non-finite number in canonical JSON".into(),
                    ));
                }
                let normalized = if f == 0.0 { 0.0 } else { f };
                let rendered = serde_json::to_string(&normalized)?;
                push_bounded(out, rendered.as_bytes(), max_bytes)
            } else {
                Err(StoreError::Corrupt(
                    "unsupported number in canonical JSON".into(),
                ))
            }
        }
        Value::String(s) => write_canonical_string(s, out, max_bytes),
        Value::Array(items) => {
            push_bounded(out, b"[", max_bytes)?;
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    push_bounded(out, b",", max_bytes)?;
                }
                write_canonical_json(item, out, max_bytes, depth + 1)?;
            }
            push_bounded(out, b"]", max_bytes)
        }
        Value::Object(map) => {
            let mut entries: Vec<(&str, &Value)> =
                map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            entries.sort_by(|(a, _), (b, _)| cmp_utf16(a, b));
            push_bounded(out, b"{", max_bytes)?;
            for (idx, (k, v)) in entries.into_iter().enumerate() {
                if idx > 0 {
                    push_bounded(out, b",", max_bytes)?;
                }
                write_canonical_string(k, out, max_bytes)?;
                push_bounded(out, b":", max_bytes)?;
                write_canonical_json(v, out, max_bytes, depth + 1)?;
            }
            push_bounded(out, b"}", max_bytes)
        }
    }
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// RFC 4648 URL-safe base64 without padding.
pub fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[(n & 0x3f) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(B64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
    }
    out
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

/// Strict canonical RFC 4648 URL-safe unpadded base64 decoder. Rejects invalid
/// lengths, non-alphabet characters, and non-zero unused trailing bits.
pub fn base64url_decode(input: &str) -> StoreResult<Vec<u8>> {
    let bytes = input.as_bytes();
    let rem = bytes.len() % 4;
    if rem == 1 {
        return Err(StoreError::InvalidTicket("invalid base64url length".into()));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3 + rem.saturating_sub(1));
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let a = b64_val(bytes[i])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        let b = b64_val(bytes[i + 1])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        let c = b64_val(bytes[i + 2])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        let d = b64_val(bytes[i + 3])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        let n = ((a as u32) << 18) | ((b as u32) << 12) | ((c as u32) << 6) | (d as u32);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    if rem == 2 {
        let a = b64_val(bytes[i])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        let b = b64_val(bytes[i + 1])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        if (b & 0x0f) != 0 {
            return Err(StoreError::InvalidTicket(
                "non-canonical base64url trailing bits".into(),
            ));
        }
        out.push((a << 2) | (b >> 4));
    } else if rem == 3 {
        let a = b64_val(bytes[i])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        let b = b64_val(bytes[i + 1])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        let c = b64_val(bytes[i + 2])
            .ok_or_else(|| StoreError::InvalidTicket("invalid base64url".into()))?;
        if (c & 0x03) != 0 {
            return Err(StoreError::InvalidTicket(
                "non-canonical base64url trailing bits".into(),
            ));
        }
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231_vectors() {
        // RFC 4231 Test Case 1
        let key1 = [0x0bu8; 20];
        let mac1 = hmac_sha256(&key1, b"Hi There");
        assert_eq!(
            hex(&mac1),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // RFC 4231 Test Case 2 ("Jefe")
        let mac2 = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex(&mac2),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 Test Case 6 (key longer than block size 64: 131 bytes of 0xaa)
        let key6 = [0xaau8; 131];
        let mac6 = hmac_sha256(
            &key6,
            b"Test Using Larger Than Block-Size Key - Hash Key First",
        );
        assert_eq!(
            hex(&mac6),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
        assert!(constant_time_eq(&mac1, &mac1));
        assert!(!constant_time_eq(&mac1, &mac2));
    }

    #[test]
    fn canonical_json_sorts_utf16_keys_and_enforces_limit() {
        // U+E000 sorts AFTER U+1F600 in UTF-16 (surrogate D83D < E000), opposite of UTF-8/scalar order.
        let value = json!({
            "\u{E000}": 1,
            "\u{1F600}": 2,
            "b": [true, null, "x\n\"\\"],
            "a": 0
        });
        let bytes = canonical_json_bytes(&value, 4096).unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(
            text,
            "{\"a\":0,\"b\":[true,null,\"x\\n\\\"\\\\\"],\"\u{1F600}\":2,\"\u{E000}\":1}"
        );
        assert!(matches!(
            canonical_json_bytes(&value, 10),
            Err(StoreError::LimitExceeded(_))
        ));
    }

    #[test]
    fn base64url_roundtrips_and_rejects_noncanonical_bits() {
        for len in 0..=16 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 13) as u8).collect();
            let enc = base64url_encode(&data);
            assert_eq!(base64url_decode(&enc).unwrap(), data);
        }
        // "AB" has trailing 4 bits = 0b0001 (non-zero -> non-canonical)
        assert!(matches!(
            base64url_decode("AB"),
            Err(StoreError::InvalidTicket(_))
        ));
        assert!(matches!(
            base64url_decode("A"),
            Err(StoreError::InvalidTicket(_))
        ));
    }

    #[test]
    fn ticket_secret_debug_is_redacted() {
        let secret = TicketSecret::generate();
        let rendered = format!("{secret:?}");
        assert_eq!(rendered, "TicketSecret([REDACTED])");
    }
}
