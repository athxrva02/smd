//! Immutable exact-source piece buffer for the reference implementation.
//!
//! Edits share unaffected source allocations. The piece descriptor array is rebuilt
//! per edit (O(pieces)); this is deliberately not the planned balanced piece tree.
//! Reads use a prefix index and copy only when the selected range crosses pieces.

use std::{borrow::Cow, fmt, ops::Range, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextError {
    InvalidRange,
    OverlappingSplices,
    LengthOverflow,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidRange => "range is invalid or splits UTF-8/CRLF",
            Self::OverlappingSplices => "splices overlap or share an insertion position",
            Self::LengthOverflow => "source length overflows the supported address space",
        })
    }
}
impl std::error::Error for TextError {}

/// Splices use coordinates in the unchanged input, not sequential edit positions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Splice {
    pub range: Range<usize>,
    pub insert: String,
}

#[derive(Debug, Clone)]
struct Piece {
    source: Arc<str>,
    range: Range<usize>,
}

impl Piece {
    fn len(&self) -> usize {
        self.range.end - self.range.start
    }
    fn text(&self) -> &str {
        &self.source[self.range.clone()]
    }
}

#[derive(Debug, Clone)]
pub struct SourceBuffer {
    pieces: Arc<[Piece]>,
    ends: Arc<[usize]>,
    len: usize,
}

impl From<&str> for SourceBuffer {
    fn from(value: &str) -> Self {
        Self::new(Arc::<str>::from(value))
    }
}

impl SourceBuffer {
    pub fn new(source: impl Into<Arc<str>>) -> Self {
        let source = source.into();
        let len = source.len();
        if len == 0 {
            return Self {
                pieces: Arc::from([]),
                ends: Arc::from([]),
                len: 0,
            };
        }
        Self {
            pieces: Arc::from([Piece {
                source,
                range: 0..len,
            }]),
            ends: Arc::from([len]),
            len,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn piece_count(&self) -> usize {
        self.pieces.len()
    }

    fn locate(&self, offset: usize) -> usize {
        self.ends.partition_point(|end| *end <= offset)
    }

    fn byte(&self, offset: usize) -> Option<u8> {
        if offset >= self.len {
            return None;
        }
        let i = self.locate(offset);
        let base = if i == 0 { 0 } else { self.ends[i - 1] };
        Some(self.pieces[i].text().as_bytes()[offset - base])
    }

    fn boundary(&self, offset: usize) -> bool {
        if offset > self.len {
            return false;
        }
        if offset > 0 && self.byte(offset - 1) == Some(b'\r') && self.byte(offset) == Some(b'\n') {
            return false;
        }
        if offset == self.len {
            return true;
        }
        let i = self.locate(offset);
        let base = if i == 0 { 0 } else { self.ends[i - 1] };
        self.pieces[i].text().is_char_boundary(offset - base)
    }

    pub fn validate_range(&self, range: &Range<usize>) -> Result<(), TextError> {
        if range.start > range.end || !self.boundary(range.start) || !self.boundary(range.end) {
            return Err(TextError::InvalidRange);
        }
        Ok(())
    }

    fn slices(&self, range: Range<usize>) -> impl Iterator<Item = &str> {
        let first = self.locate(range.start);
        let mut base = if first == 0 { 0 } else { self.ends[first - 1] };
        self.pieces[first..]
            .iter()
            .take_while(move |piece| {
                let inside = base < range.end;
                base += piece.len();
                inside
            })
            .scan(
                if first == 0 { 0 } else { self.ends[first - 1] },
                move |base, piece| {
                    let start = range.start.saturating_sub(*base);
                    let end = (range.end - *base).min(piece.len());
                    *base += piece.len();
                    Some(&piece.text()[start..end])
                },
            )
    }

    pub fn read(&self, range: Range<usize>) -> Result<Cow<'_, str>, TextError> {
        self.validate_range(&range)?;
        if range.is_empty() {
            return Ok(Cow::Borrowed(""));
        }
        let i = self.locate(range.start);
        let base = if i == 0 { 0 } else { self.ends[i - 1] };
        if range.end <= self.ends[i] {
            return Ok(Cow::Borrowed(
                &self.pieces[i].text()[range.start - base..range.end - base],
            ));
        }
        let mut result = String::with_capacity(range.len());
        for text in self.slices(range) {
            result.push_str(text);
        }
        Ok(Cow::Owned(result))
    }

    /// Explicit full materialization; callers should prefer bounded `read`.
    pub fn to_source(&self) -> String {
        let mut output = String::with_capacity(self.len);
        for piece in self.pieces.iter() {
            output.push_str(piece.text());
        }
        output
    }

    fn copy_pieces(&self, range: Range<usize>, output: &mut Vec<Piece>) {
        if range.is_empty() {
            return;
        }
        let first = self.locate(range.start);
        let mut base = if first == 0 { 0 } else { self.ends[first - 1] };
        for piece in &self.pieces[first..] {
            if base >= range.end {
                break;
            }
            let start = range.start.saturating_sub(base);
            let end = (range.end - base).min(piece.len());
            output.push(Piece {
                source: piece.source.clone(),
                range: piece.range.start + start..piece.range.start + end,
            });
            base += piece.len();
        }
    }

    pub fn apply(&self, splices: &[Splice]) -> Result<Self, TextError> {
        let mut edits: Vec<_> = splices.iter().collect();
        edits.sort_by_key(|s| (s.range.start, s.range.end));
        let mut expected_len = self.len;
        let mut previous: Option<&Range<usize>> = None;
        for edit in &edits {
            self.validate_range(&edit.range)?;
            if let Some(last) = previous
                && (edit.range.start < last.end
                    || (edit.range.start == last.start
                        && (last.is_empty() || edit.range.is_empty())))
            {
                return Err(TextError::OverlappingSplices);
            }
            expected_len = expected_len
                .checked_sub(edit.range.len())
                .and_then(|n| n.checked_add(edit.insert.len()))
                .ok_or(TextError::LengthOverflow)?;
            previous = Some(&edit.range);
        }
        if edits.is_empty() {
            return Ok(self.clone());
        }
        let mut pieces = Vec::with_capacity(self.pieces.len() + edits.len() * 2);
        let mut cursor = 0;
        for edit in edits {
            self.copy_pieces(cursor..edit.range.start, &mut pieces);
            if !edit.insert.is_empty() {
                pieces.push(Piece {
                    source: Arc::from(edit.insert.as_str()),
                    range: 0..edit.insert.len(),
                });
            }
            cursor = edit.range.end;
        }
        self.copy_pieces(cursor..self.len, &mut pieces);
        let mut compact: Vec<Piece> = Vec::with_capacity(pieces.len());
        for piece in pieces {
            if let Some(last) = compact.last_mut()
                && Arc::ptr_eq(&last.source, &piece.source)
                && last.range.end == piece.range.start
            {
                last.range.end = piece.range.end;
                continue;
            }
            compact.push(piece);
        }
        let mut ends = Vec::with_capacity(compact.len());
        let mut len = 0usize;
        for piece in &compact {
            len = len
                .checked_add(piece.len())
                .ok_or(TextError::LengthOverflow)?;
            ends.push(len);
        }
        debug_assert_eq!(len, expected_len);
        Ok(Self {
            pieces: compact.into(),
            ends: ends.into(),
            len,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn snapshots_share_unchanged_source_and_selected_reads() {
        let original = SourceBuffer::from("α original\r\nlast");
        let changed = original
            .apply(&[Splice {
                range: 3..11,
                insert: "edited".into(),
            }])
            .unwrap();
        assert_eq!(original.to_source(), "α original\r\nlast");
        assert_eq!(changed.to_source(), "α edited\r\nlast");
        assert!(Arc::ptr_eq(
            &original.pieces[0].source,
            &changed.pieces[0].source
        ));
        assert!(matches!(changed.read(0..2).unwrap(), Cow::Borrowed(_)));
        assert_eq!(changed.read(0..8).unwrap(), "α edite");
    }

    #[test]
    fn rejects_invalid_boundaries_overlap_and_duplicate_insertions() {
        let source = SourceBuffer::from("é\r\nx");
        assert_eq!(source.read(1..2), Err(TextError::InvalidRange));
        assert_eq!(source.read(0..3), Err(TextError::InvalidRange));
        let insert = Splice {
            range: 4..4,
            insert: "z".into(),
        };
        assert_eq!(
            source.apply(&[insert.clone(), insert]).unwrap_err(),
            TextError::OverlappingSplices
        );
        assert!(SourceBuffer::from("").read(0..0).is_ok());
    }

    proptest! {
        #[test]
        fn edits_match_flat_reference(chars in prop::collection::vec(any::<char>(), 0..128), edits in prop::collection::vec((any::<usize>(), any::<usize>(), "[^\\r\\n]{0,16}"), 0..40)) {
            let mut flat: String = chars.into_iter().collect();
            let mut buffer = SourceBuffer::from(flat.as_str());
            for (a,b,replacement) in edits {
                let mut boundaries: Vec<_> = flat.char_indices().map(|(i,_)| i).chain(std::iter::once(flat.len())).filter(|i| !(*i > 0 && flat.as_bytes()[*i-1] == b'\r' && flat.as_bytes().get(*i) == Some(&b'\n'))).collect();
                boundaries.sort_unstable(); boundaries.dedup();
                let x = boundaries[a % boundaries.len()]; let y = boundaries[b % boundaries.len()];
                let range = x.min(y)..x.max(y);
                let old = buffer.clone(); let previous = flat.clone();
                buffer = buffer.apply(&[Splice {range: range.clone(),insert:replacement.clone()}]).unwrap();
                flat.replace_range(range, &replacement);
                prop_assert_eq!(buffer.to_source(), flat.clone());
                prop_assert_eq!(old.to_source(), previous);
                prop_assert_eq!(buffer.len(), flat.len());
                let selected: Vec<_> = flat.char_indices().map(|(i,_)| i).chain(std::iter::once(flat.len())).filter(|i| !(*i > 0 && flat.as_bytes()[*i-1] == b'\r' && flat.as_bytes().get(*i) == Some(&b'\n'))).collect();
                let x=selected[a % selected.len()]; let y=selected[b % selected.len()];
                let range=x.min(y)..x.max(y);
                let actual=buffer.read(range.clone()).unwrap();
                prop_assert_eq!(actual.as_ref(), &flat[range]);
            }
        }
    }
}
