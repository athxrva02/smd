use crate::{ErrorKind, Result, SmdError};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, str::FromStr};
use uuid::{Uuid, Variant, Version};

pub(crate) fn validate_uuid(value: Uuid) -> Result<Uuid> {
    if value.get_version() != Some(Version::Random) || value.get_variant() != Variant::RFC4122 {
        return Err(SmdError::new(
            ErrorKind::InvalidIdentity,
            "identity must be an RFC 4122-variant UUIDv4",
        ));
    }
    Ok(value)
}

pub(crate) fn parse_uuid(value: &str) -> Result<Uuid> {
    let parsed = Uuid::parse_str(value)
        .map_err(|_| SmdError::new(ErrorKind::InvalidIdentity, "invalid UUID"))?;
    if parsed.hyphenated().to_string() != value {
        return Err(SmdError::new(
            ErrorKind::InvalidIdentity,
            "UUID must use lowercase canonical hyphenated spelling",
        ));
    }
    validate_uuid(parsed)
}

macro_rules! identity {
    ($name:ident, $prefix:literal) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
        pub struct $name(Uuid);

        impl $name {
            pub fn new() -> Self {
                Self(Uuid::new_v4())
            }

            pub fn from_uuid(value: Uuid) -> Result<Self> {
                validate_uuid(value).map(Self)
            }

            pub const fn as_uuid(self) -> Uuid {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "_{}"), self.0.hyphenated())
            }
        }

        impl FromStr for $name {
            type Err = SmdError;

            fn from_str(value: &str) -> Result<Self> {
                let value = value.strip_prefix(concat!($prefix, "_")).ok_or_else(|| {
                    SmdError::new(
                        ErrorKind::InvalidIdentity,
                        concat!("expected ", $prefix, "_ identity"),
                    )
                })?;
                parse_uuid(value).map(Self)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                value.parse().map_err(de::Error::custom)
            }
        }
    };
}

identity!(WorkspaceId, "ws");
identity!(DocumentId, "doc");
identity!(BlockId, "blk");
identity!(ProposalId, "prop");
identity!(TransactionId, "tx");
identity!(ContextId, "ctx");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_roundtrip_preserves_type_and_uuid() {
        let id = DocumentId::new();
        let encoded = serde_json::to_string(&id).unwrap();
        assert_eq!(serde_json::from_str::<DocumentId>(&encoded).unwrap(), id);
        assert!(encoded.starts_with("\"doc_"));
        assert!(serde_json::from_str::<BlockId>(&encoded).is_err());
    }

    #[test]
    fn noncanonical_or_nonrandom_ids_are_rejected() {
        for value in [
            "doc_00000000-0000-0000-0000-000000000000",
            "doc_00000000-0000-5000-8000-000000000000",
            "doc_00000000-0000-4000-0000-000000000000",
            "doc_ffffffff-ffff-4fff-8fff-FFFFFFFFFFFF",
            "doc_00000000000040008000000000000000",
            "doc_{00000000-0000-4000-8000-000000000000}",
        ] {
            assert!(value.parse::<DocumentId>().is_err(), "accepted {value}");
        }
    }
}
