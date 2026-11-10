use crate::{ErrorKind, Result, SmdError};
use serde::{Deserialize, Serialize};

/// A half-open UTF-8 byte range. Source-dependent invariants require `validate`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawRange")]
pub struct SourceRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRange {
    start: usize,
    end: usize,
}

impl TryFrom<RawRange> for SourceRange {
    type Error = SmdError;
    fn try_from(raw: RawRange) -> Result<Self> {
        Self::new(raw.start, raw.end)
    }
}

impl SourceRange {
    pub fn new(start: usize, end: usize) -> Result<Self> {
        if start > end {
            return Err(SmdError::new(
                ErrorKind::InvalidRange,
                "range start exceeds end",
            ));
        }
        Ok(Self { start, end })
    }

    pub fn validate(self, source: &str) -> Result<()> {
        if self.start > self.end || self.end > source.len() {
            return Err(SmdError::new(
                ErrorKind::InvalidRange,
                "range is outside source",
            ));
        }
        for offset in [self.start, self.end] {
            validate_boundary(source, offset)?;
        }
        Ok(())
    }

    pub fn slice(self, source: &str) -> Result<&str> {
        self.validate(source)?;
        Ok(&source[self.start..self.end])
    }

    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    pub const fn contains(self, other: Self) -> bool {
        self.start <= other.start && self.end >= other.end
    }
}

fn validate_boundary(source: &str, offset: usize) -> Result<()> {
    if !source.is_char_boundary(offset) {
        return Err(SmdError::new(
            ErrorKind::InvalidRange,
            "offset splits a UTF-8 scalar",
        ));
    }
    let bytes = source.as_bytes();
    if offset > 0 && offset < bytes.len() && bytes[offset - 1] == b'\r' && bytes[offset] == b'\n' {
        return Err(SmdError::new(
            ErrorKind::InvalidRange,
            "offset splits a CRLF pair",
        ));
    }
    Ok(())
}

/// Human display coordinates: line starts at one, UTF-8 byte column at zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineColumn {
    pub line: usize,
    pub column: usize,
}

impl LineColumn {
    /// Reference conversion. The indexed engine can replace its linear scan.
    pub fn at(source: &str, offset: usize) -> Result<Self> {
        SourceRange::new(offset, offset)?.validate(source)?;
        let mut line = 1;
        let mut start = 0;
        let bytes = source.as_bytes();
        let mut cursor = 0;
        while cursor < offset {
            match bytes[cursor] {
                b'\r' => {
                    cursor += 1;
                    if cursor < offset && bytes[cursor] == b'\n' {
                        cursor += 1;
                    }
                    line += 1;
                    start = cursor;
                }
                b'\n' => {
                    cursor += 1;
                    line += 1;
                    start = cursor;
                }
                _ => cursor += 1,
            }
        }
        Ok(Self {
            line,
            column: offset - start,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ranges_reject_unicode_and_crlf_splits_without_panicking() {
        let text = "aé\r\nz";
        assert_eq!(SourceRange::new(1, 3).unwrap().slice(text).unwrap(), "é");
        for range in [
            SourceRange { start: 2, end: 3 },
            SourceRange { start: 0, end: 4 },
            SourceRange {
                start: 99,
                end: 100,
            },
            SourceRange { start: 3, end: 1 },
        ] {
            assert!(range.validate(text).is_err());
        }
        assert!(serde_json::from_str::<SourceRange>(r#"{"start":2,"end":1}"#).is_err());
        assert!(serde_json::from_str::<SourceRange>(r#"{"start":0,"end":1,"typo":1}"#).is_err());
    }
    #[test]
    fn coordinates_count_bytes_and_mixed_line_endings() {
        let text = "é\r\na\rb\nc";
        assert_eq!(
            LineColumn::at(text, 2).unwrap(),
            LineColumn { line: 1, column: 2 }
        );
        assert!(LineColumn::at(text, 3).is_err());
        assert_eq!(
            LineColumn::at(text, 4).unwrap(),
            LineColumn { line: 2, column: 0 }
        );
        assert_eq!(
            LineColumn::at(text, text.len()).unwrap(),
            LineColumn { line: 4, column: 1 }
        );
    }
}
