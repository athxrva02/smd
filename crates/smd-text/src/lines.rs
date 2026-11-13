//! Per-allocation newline index and composable subtree line summaries.
//!
//! CR, LF and CRLF each count as one separator. A CRLF formed across two
//! pieces is counted once when their summaries are joined. The index is built
//! once for inserted source and shared by every slice of that allocation.
use std::{ops::Range, sync::Arc};

#[derive(Debug)]
pub(super) struct Chunk {
    pub text: Arc<str>,
    pub hash: [u8; 32],
    break_ends: Box<[usize]>,
}

impl Chunk {
    pub fn new(text: Arc<str>) -> Arc<Self> {
        let bytes = text.as_bytes();
        let mut ends = Vec::new();
        let mut cursor = 0;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'\r' => {
                    cursor += 1;
                    if bytes.get(cursor) == Some(&b'\n') {
                        cursor += 1;
                    }
                    ends.push(cursor);
                }
                b'\n' => {
                    cursor += 1;
                    ends.push(cursor);
                }
                _ => cursor += 1,
            }
        }
        let hash = super::objects::hash_chunk(&text);
        super::diagnostics::chunk_allocated();
        Arc::new(Self {
            text,
            hash,
            break_ends: ends.into_boxed_slice(),
        })
    }

    pub fn index_bytes(&self) -> usize {
        std::mem::size_of_val(self.break_ends.as_ref())
    }

    pub fn lines(&self, range: Range<usize>) -> Lines {
        if range.is_empty() {
            return Lines::default();
        }
        let first = self.break_ends.partition_point(|end| *end <= range.start);
        let last = self.break_ends.partition_point(|end| *end <= range.end);
        let bytes = self.text.as_bytes();
        // Also support an internal slice ending between CR and LF. This makes
        // the summary independent of how source pieces were constructed.
        let clipped_crlf = bytes[range.end - 1] == b'\r' && bytes.get(range.end) == Some(&b'\n');
        let breaks = last - first + usize::from(clipped_crlf);
        let trailing = if clipped_crlf {
            0
        } else if last > first {
            range.end - self.break_ends[last - 1]
        } else {
            range.len()
        };
        Lines {
            breaks,
            trailing,
            starts_lf: bytes[range.start] == b'\n',
            ends_cr: bytes[range.end - 1] == b'\r',
        }
    }

    /// End of a 1-based separator within a piece, relative to that piece.
    pub fn break_end(&self, range: Range<usize>, ordinal: usize) -> usize {
        let first = self.break_ends.partition_point(|end| *end <= range.start);
        self.break_ends[first + ordinal - 1].min(range.end) - range.start
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Lines {
    pub breaks: usize,
    pub trailing: usize,
    pub starts_lf: bool,
    pub ends_cr: bool,
}

impl Lines {
    pub fn concat(self, left_bytes: usize, right: Self, right_bytes: usize) -> Self {
        if left_bytes == 0 {
            return right;
        }
        if right_bytes == 0 {
            return self;
        }
        Self {
            breaks: self.breaks + right.breaks - usize::from(self.ends_cr && right.starts_lf),
            trailing: if right.breaks > 0 {
                right.trailing
            } else {
                self.trailing + right_bytes
            },
            starts_lf: self.starts_lf,
            ends_cr: right.ends_cr,
        }
    }
}
