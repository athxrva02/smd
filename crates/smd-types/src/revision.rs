use crate::{ErrorKind, Result, SmdError, identity};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, str::FromStr};
use uuid::Uuid;

/// Nonnegative signed-64-bit sequence, serialized as a decimal string.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Sequence(u64);

impl Sequence {
    pub const ZERO: Self = Self(0);
    pub const MAX: Self = Self(i64::MAX as u64);

    pub fn new(value: u64) -> Result<Self> {
        if value > i64::MAX as u64 {
            return Err(SmdError::new(
                ErrorKind::SequenceExhausted,
                "sequence exceeds i64::MAX",
            ));
        }
        Ok(Self(value))
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    pub fn next(self) -> Result<Self> {
        self.0
            .checked_add(1)
            .ok_or_else(|| SmdError::new(ErrorKind::SequenceExhausted, "sequence overflow"))
            .and_then(Self::new)
    }
}

impl FromStr for Sequence {
    type Err = SmdError;
    fn from_str(value: &str) -> Result<Self> {
        if value.is_empty()
            || value.len() > 19
            || !value.bytes().all(|b| b.is_ascii_digit())
            || (value.len() > 1 && value.starts_with('0'))
        {
            return Err(SmdError::new(
                ErrorKind::InvalidRevision,
                "sequence must use canonical unsigned decimal spelling",
            ));
        }
        let parsed = value
            .parse()
            .map_err(|_| SmdError::new(ErrorKind::InvalidRevision, "invalid sequence"))?;
        Self::new(parsed)
    }
}

impl fmt::Display for Sequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl Serialize for Sequence {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Sequence {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Epoch(Uuid);
impl Epoch {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
    pub fn from_uuid(uuid: Uuid) -> Result<Self> {
        identity::validate_uuid(uuid).map(Self)
    }
    pub const fn as_uuid(self) -> Uuid {
        self.0
    }
}
impl Default for Epoch {
    fn default() -> Self {
        Self::new()
    }
}
impl fmt::Display for Epoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.hyphenated().fmt(f)
    }
}
impl FromStr for Epoch {
    type Err = SmdError;
    fn from_str(value: &str) -> Result<Self> {
        identity::parse_uuid(value).map(Self)
    }
}
impl Serialize for Epoch {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Epoch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Revision {
    epoch: Epoch,
    sequence: Sequence,
}
impl Revision {
    pub fn new(epoch: Uuid, sequence: u64) -> Result<Self> {
        Ok(Self {
            epoch: Epoch::from_uuid(epoch)?,
            sequence: Sequence::new(sequence)?,
        })
    }
    pub const fn epoch(self) -> Uuid {
        self.epoch.as_uuid()
    }
    pub const fn sequence(self) -> u64 {
        self.sequence.get()
    }
    pub fn next(self) -> Result<Self> {
        Ok(Self {
            epoch: self.epoch,
            sequence: self.sequence.next()?,
        })
    }
}
impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "r:{}:{}", self.epoch, self.sequence)
    }
}
impl FromStr for Revision {
    type Err = SmdError;
    fn from_str(value: &str) -> Result<Self> {
        let value = value.strip_prefix("r:").ok_or_else(|| {
            SmdError::new(ErrorKind::InvalidRevision, "revision must start with r:")
        })?;
        let (epoch, sequence) = value.split_once(':').ok_or_else(|| {
            SmdError::new(
                ErrorKind::InvalidRevision,
                "revision must contain epoch and sequence",
            )
        })?;
        Ok(Self {
            epoch: epoch
                .parse()
                .map_err(|_| SmdError::new(ErrorKind::InvalidRevision, "invalid revision epoch"))?,
            sequence: sequence.parse()?,
        })
    }
}
impl Serialize for Revision {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<'de> Deserialize<'de> for Revision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub epoch: Epoch,
    pub sequence: Sequence,
}
impl Snapshot {
    pub fn new(epoch: Uuid, sequence: u64) -> Result<Self> {
        Ok(Self {
            epoch: Epoch::from_uuid(epoch)?,
            sequence: Sequence::new(sequence)?,
        })
    }
    pub const fn revision(self) -> Revision {
        Revision {
            epoch: self.epoch,
            sequence: self.sequence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    #[test]
    fn strict_sequence_spelling_and_overflow() {
        for value in [
            "",
            "00",
            "01",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1.0",
            "1e3",
            "9223372036854775808",
            "18446744073709551615",
        ] {
            assert!(value.parse::<Sequence>().is_err(), "accepted {value}");
        }
        assert!(Sequence::MAX.next().is_err());
        assert!(serde_json::from_str::<Sequence>("1").is_err());
        assert_eq!(serde_json::to_string(&Sequence::ZERO).unwrap(), "\"0\"");
    }
    #[test]
    fn revision_roundtrip_and_extra_components() {
        let revision = Revision::new(Uuid::new_v4(), 42).unwrap();
        assert_eq!(revision.to_string().parse::<Revision>().unwrap(), revision);
        assert_eq!(
            serde_json::from_str::<Revision>(&serde_json::to_string(&revision).unwrap()).unwrap(),
            revision
        );
        assert!(format!("{revision}:99").parse::<Revision>().is_err());
        assert!(Revision::new(Uuid::nil(), 0).is_err());
    }
    proptest! {
        #[test]
        fn all_supported_sequences_roundtrip(value in 0..=i64::MAX as u64) {
            let seq = Sequence::new(value).unwrap();
            prop_assert_eq!(seq.to_string().parse::<Sequence>().unwrap(), seq);
            prop_assert_eq!(serde_json::from_str::<Sequence>(&serde_json::to_string(&seq).unwrap()).unwrap(), seq);
        }
    }
}
