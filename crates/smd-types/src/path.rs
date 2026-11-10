use crate::{ErrorKind, Result, SmdError};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{fmt, str::FromStr};

/// Lexically safe slash-separated relative path, preserving Unicode spelling.
///
/// A validated value does not prove filesystem containment. The authority must
/// independently refuse symlinks, destination collisions and filesystem aliases.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct RelativePath(String);

impl RelativePath {
    pub const MAX_BYTES: usize = 4096;

    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty() || value.len() > Self::MAX_BYTES {
            return Err(SmdError::new(
                ErrorKind::InvalidPath,
                "path is empty or exceeds 4096 UTF-8 bytes",
            ));
        }
        if value.starts_with('/')
            || value.contains('\\')
            || value.bytes().any(|b| b.is_ascii_control())
        {
            return Err(SmdError::new(
                ErrorKind::InvalidPath,
                "path must be relative and contain no backslashes or control bytes",
            ));
        }
        // Reject drive-relative paths as well as drive-absolute paths even on Unix.
        let first = value.split('/').next().unwrap_or_default().as_bytes();
        if first.len() >= 2 && first[0].is_ascii_alphabetic() && first[1] == b':' {
            return Err(SmdError::new(
                ErrorKind::InvalidPath,
                "drive paths are not workspace-relative paths",
            ));
        }
        for component in value.split('/') {
            if component.is_empty()
                || component == "."
                || component == ".."
                || component.eq_ignore_ascii_case(".smd")
            {
                return Err(SmdError::new(
                    ErrorKind::InvalidPath,
                    "empty, traversal or reserved path component",
                ));
            }
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Display for RelativePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl FromStr for RelativePath {
    type Err = SmdError;
    fn from_str(value: &str) -> Result<Self> {
        Self::new(value)
    }
}
impl Serialize for RelativePath {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}
impl<'de> Deserialize<'de> for RelativePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_traversal_and_platform_alias_paths() {
        for value in [
            "",
            "/abs",
            "../x",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            "C:x",
            "C:/x",
            "a\\b",
            "x\0y",
            "x\ny",
            ".smd/state.sqlite",
            "a/.SMD/x",
        ] {
            assert!(RelativePath::new(value).is_err(), "accepted {value:?}");
        }
    }
    #[test]
    fn unicode_spelling_is_not_normalized() {
        let composed = RelativePath::new("docs/café.md").unwrap();
        let decomposed = RelativePath::new("docs/cafe\u{301}.md").unwrap();
        assert_ne!(composed, decomposed);
        assert_eq!(
            serde_json::from_str::<RelativePath>(&serde_json::to_string(&composed).unwrap())
                .unwrap(),
            composed
        );
        assert_eq!(
            RelativePath::new("notes with spaces.md").unwrap().as_str(),
            "notes with spaces.md"
        );
    }
}
