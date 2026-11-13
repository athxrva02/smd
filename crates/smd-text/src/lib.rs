//! Persistent, exact-source AVL piece tree.
//!
//! Snapshots share immutable nodes and source allocations. Splits and joins copy
//! only tree paths; K splices cost O(K (log(P + K) + log(L + 1))) tree/index
//! work for P pieces and at most L separators in a source allocation, plus
//! inserted bytes. Dropping the last reference to a snapshot also
//! costs time proportional to the nodes it reclaims. Range reads visit only
//! intersecting subtrees.
//! Standalone persistent metadata and interval indexes accompany the source
//! tree. Cached representation hashes and bounded native object encoding live
//! in `objects`; authority/parser integration is outside these primitives.
//! Newline indexes are built
//! once per source allocation; splitting a piece uses binary searches instead
//! of rescanning retained source bytes.

use smd_types::LineColumn;
use std::{borrow::Cow, collections::HashSet, fmt, io, ops::Range, sync::Arc};

pub mod diagnostics;
mod lines;
pub mod map;
pub mod objects;
pub mod positions;
use lines::{Chunk, Lines};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextError {
    InvalidRange,
    InvalidPosition,
    OverlappingSplices,
    LengthOverflow,
    MaterializationLimit,
    AllocationFailed,
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidRange => "range is invalid or splits UTF-8/CRLF",
            Self::InvalidPosition => "line/column is outside source or splits UTF-8/CRLF",
            Self::OverlappingSplices => "splices overlap or share an insertion position",
            Self::AllocationFailed => "unable to reserve materialization buffer",
            Self::MaterializationLimit => "materialization exceeds caller byte reservation",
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
    source: Arc<Chunk>,
    range: Range<usize>,
}

impl Piece {
    fn len(&self) -> usize {
        self.range.end - self.range.start
    }
    fn text(&self) -> &str {
        &self.source.text[self.range.clone()]
    }
}

type Link = Option<Arc<Node>>;

#[derive(Debug)]
struct Node {
    bytes: usize,
    pieces: usize,
    height: usize,
    lines: Lines,
    hash: [u8; 32],
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    Leaf(Piece),
    Branch { left: Arc<Node>, right: Arc<Node> },
}

impl Node {
    fn leaf(piece: Piece) -> Arc<Self> {
        debug_assert!(piece.len() > 0);
        let bytes = piece.len();
        let lines = piece.source.lines(piece.range.clone());
        let hash = objects::hash_leaf(
            piece.source.hash,
            piece.range.start,
            piece.range.end,
            bytes,
            lines.breaks,
            lines.trailing,
        );
        diagnostics::node_allocated();
        Arc::new(Self {
            bytes,
            lines,
            hash,
            pieces: 1,
            height: 1,
            kind: Kind::Leaf(piece),
        })
    }
    fn branch(left: Arc<Self>, right: Arc<Self>) -> Arc<Self> {
        let bytes = left.bytes + right.bytes;
        let lines = left.lines.concat(left.bytes, right.lines, right.bytes);
        let pieces = left.pieces + right.pieces;
        let height = 1 + left.height.max(right.height);
        let hash = objects::hash_branch(
            left.hash,
            right.hash,
            bytes,
            lines.breaks,
            lines.trailing,
            pieces,
            height,
        );
        diagnostics::node_allocated();
        Arc::new(Self {
            bytes,
            lines,
            hash,
            pieces,
            height,
            kind: Kind::Branch { left, right },
        })
    }

    fn children(&self) -> (&Arc<Self>, &Arc<Self>) {
        match &self.kind {
            Kind::Branch { left, right } => (left, right),
            Kind::Leaf(_) => unreachable!("a tall AVL node must be a branch"),
        }
    }

    /// Restore balance after a join changes one child height by at most one.
    fn balance(left: Arc<Self>, right: Arc<Self>) -> Arc<Self> {
        if left.height > right.height + 1 {
            let (ll, lr) = left.children();
            if ll.height >= lr.height {
                Self::branch(ll.clone(), Self::branch(lr.clone(), right))
            } else {
                let (lrl, lrr) = lr.children();
                Self::branch(
                    Self::branch(ll.clone(), lrl.clone()),
                    Self::branch(lrr.clone(), right),
                )
            }
        } else if right.height > left.height + 1 {
            let (rl, rr) = right.children();
            if rr.height >= rl.height {
                Self::branch(Self::branch(left, rl.clone()), rr.clone())
            } else {
                let (rll, rlr) = rl.children();
                Self::branch(
                    Self::branch(left, rll.clone()),
                    Self::branch(rlr.clone(), rr.clone()),
                )
            }
        } else {
            Self::branch(left, right)
        }
    }
}

/// Concatenate trees of arbitrary heights while retaining untouched subtrees.
fn join(left: Link, right: Link) -> Link {
    match (left, right) {
        (None, other) | (other, None) => other,
        (Some(left), Some(right)) => {
            if left.height > right.height + 1 {
                let (ll, lr) = left.children();
                let tail = join(Some(lr.clone()), Some(right)).unwrap();
                Some(Node::balance(ll.clone(), tail))
            } else if right.height > left.height + 1 {
                let (rl, rr) = right.children();
                let head = join(Some(left), Some(rl.clone())).unwrap();
                Some(Node::balance(head, rr.clone()))
            } else {
                Some(Node::branch(left, right))
            }
        }
    }
}

/// Split at a previously validated UTF-8 byte boundary, sharing source slices.
fn split(root: Link, offset: usize) -> (Link, Link) {
    let Some(node) = root else {
        debug_assert_eq!(offset, 0);
        return (None, None);
    };
    if offset == 0 {
        return (None, Some(node));
    }
    if offset == node.bytes {
        return (Some(node), None);
    }
    match &node.kind {
        Kind::Leaf(piece) => {
            let middle = piece.range.start + offset;
            (
                Some(Node::leaf(Piece {
                    source: piece.source.clone(),
                    range: piece.range.start..middle,
                })),
                Some(Node::leaf(Piece {
                    source: piece.source.clone(),
                    range: middle..piece.range.end,
                })),
            )
        }
        Kind::Branch { left, right } => {
            if offset < left.bytes {
                let (head, tail) = split(Some(left.clone()), offset);
                (head, join(tail, Some(right.clone())))
            } else {
                let (head, tail) = split(Some(right.clone()), offset - left.bytes);
                (join(Some(left.clone()), head), tail)
            }
        }
    }
}

/// Measure a prefix, allowing an internal prefix between CR and LF. Public
/// coordinate calls validate that boundary before using its result.
fn prefix_lines(node: &Node, offset: usize) -> Lines {
    if offset == 0 {
        return Lines::default();
    }
    if offset == node.bytes {
        return node.lines;
    }
    match &node.kind {
        Kind::Leaf(piece) => piece
            .source
            .lines(piece.range.start..piece.range.start + offset),
        Kind::Branch { left, right } => {
            if offset <= left.bytes {
                prefix_lines(left, offset)
            } else {
                left.lines.concat(
                    left.bytes,
                    prefix_lines(right, offset - left.bytes),
                    offset - left.bytes,
                )
            }
        }
    }
}

/// Select the end of the nth logical separator. When a CRLF crosses children,
/// the last left separator ends one byte into the right child; right's first
/// LF separator has already been counted and must be skipped for later ranks.
fn separator_end(node: &Node, ordinal: usize) -> usize {
    debug_assert!(ordinal > 0 && ordinal <= node.lines.breaks);
    match &node.kind {
        Kind::Leaf(piece) => piece.source.break_end(piece.range.clone(), ordinal),
        Kind::Branch { left, right } => {
            let cross_crlf = left.lines.ends_cr && right.lines.starts_lf;
            if cross_crlf && ordinal == left.lines.breaks {
                left.bytes + 1
            } else if ordinal <= left.lines.breaks {
                separator_end(left, ordinal)
            } else {
                left.bytes
                    + separator_end(right, ordinal - left.lines.breaks + usize::from(cross_crlf))
            }
        }
    }
}

fn visit<E>(
    node: &Node,
    range: Range<usize>,
    visitor: &mut impl FnMut(&str) -> Result<(), E>,
) -> Result<(), E> {
    if range.is_empty() {
        return Ok(());
    }
    match &node.kind {
        Kind::Leaf(piece) => visitor(&piece.text()[range]),
        Kind::Branch { left, right } => {
            if range.start < left.bytes {
                visit(left, range.start..range.end.min(left.bytes), visitor)?;
            }
            if range.end > left.bytes {
                visit(
                    right,
                    range.start.saturating_sub(left.bytes)..range.end - left.bytes,
                    visitor,
                )?;
            }
            Ok(())
        }
    }
}

/// Unique reachable allocations across one or more retained snapshots.
/// Source bytes include whole backing allocations, even for small live slices.
/// Counts exclude allocator/Arc headers, Vec traversal storage, and engine state.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RetentionStats {
    pub nodes: usize,
    pub leaf_nodes: usize,
    pub max_height: usize,
    pub indexed_chunks: usize,
    pub source_allocations: usize,
    pub source_bytes: usize,
    pub line_index_bytes: usize,
    pub node_payload_bytes: usize,
    pub chunk_payload_bytes: usize,
}

/// Experimental native layout target, not a public format constant.
pub const TEXT_CHUNK_BYTES: usize = 16 * 1024;
fn from_text(text: &str) -> Link {
    let mut leaves = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = (start + TEXT_CHUNK_BYTES).min(text.len());
        while !text.is_char_boundary(end)
            || (end < text.len()
                && text.as_bytes()[end - 1] == b'\r'
                && text.as_bytes()[end] == b'\n')
        {
            end -= 1;
        }
        diagnostics::source_allocated(end - start);
        leaves.push(Node::leaf(Piece {
            source: Chunk::new(Arc::from(&text[start..end])),
            range: 0..end - start,
        }));
        start = end;
    }
    fn balanced(nodes: &[Arc<Node>]) -> Link {
        match nodes.len() {
            0 => None,
            1 => Some(nodes[0].clone()),
            n => Some(Node::branch(
                balanced(&nodes[..n / 2]).unwrap(),
                balanced(&nodes[n / 2..]).unwrap(),
            )),
        }
    }
    balanced(&leaves)
}

impl RetentionStats {
    /// Unique retained source/index/node/chunk payload bytes; allocator and Arc
    /// headers are excluded. Counts saturate only if diagnostic sums overflow.
    pub fn retained_payload_bytes(&self) -> usize {
        self.source_bytes
            .saturating_add(self.line_index_bytes)
            .saturating_add(self.node_payload_bytes)
            .saturating_add(self.chunk_payload_bytes)
    }
}

#[derive(Debug, Clone)]
pub struct SourceBuffer {
    root: Link,
}

impl From<&str> for SourceBuffer {
    fn from(value: &str) -> Self {
        Self {
            root: from_text(value),
        }
    }
}

impl SourceBuffer {
    pub fn new(source: impl Into<Arc<str>>) -> Self {
        let source = source.into();
        let root = if source.is_empty() {
            None
        } else if source.len() <= TEXT_CHUNK_BYTES {
            let len = source.len();
            Some(Node::leaf(Piece {
                source: Chunk::new(source),
                range: 0..len,
            }))
        } else {
            from_text(&source)
        };
        Self { root }
    }

    /// Representation digest; tree shape is significant, unlike a raw-source digest.
    pub fn root_hash(&self) -> [u8; 32] {
        self.root
            .as_ref()
            .map_or_else(objects::hash_empty, |node| node.hash)
    }

    pub fn len(&self) -> usize {
        self.root.as_ref().map_or(0, |node| node.bytes)
    }
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }
    pub fn piece_count(&self) -> usize {
        self.root.as_ref().map_or(0, |node| node.pieces)
    }

    /// Inspect retained memory without counting shared nodes/indexes/source twice.
    /// O(unique reachable nodes); diagnostic use only, never on a read hot path.
    pub fn retained_stats(snapshots: &[&Self]) -> RetentionStats {
        let mut stats = RetentionStats::default();
        let mut nodes = HashSet::new();
        let mut chunks = HashSet::new();
        let mut sources = HashSet::new();
        let mut pending = Vec::new();
        for source in snapshots {
            if let Some(root) = &source.root {
                stats.max_height = stats.max_height.max(root.height);
                pending.push(root);
            }
        }
        while let Some(node) = pending.pop() {
            if !nodes.insert(Arc::as_ptr(node)) {
                continue;
            }
            stats.nodes += 1;
            stats.node_payload_bytes += std::mem::size_of::<Node>();
            match &node.kind {
                Kind::Leaf(piece) => {
                    stats.leaf_nodes += 1;
                    if chunks.insert(Arc::as_ptr(&piece.source)) {
                        stats.indexed_chunks += 1;
                        stats.chunk_payload_bytes += std::mem::size_of::<Chunk>();
                        stats.line_index_bytes += piece.source.index_bytes();
                    }
                    if sources.insert(Arc::as_ptr(&piece.source.text) as *const u8) {
                        stats.source_allocations += 1;
                        stats.source_bytes += piece.source.text.len();
                    }
                }
                Kind::Branch { left, right } => {
                    pending.push(left);
                    pending.push(right);
                }
            }
        }
        stats
    }

    /// Number of logical lines (CR, LF and CRLF separators); empty source has one.
    pub fn line_count(&self) -> usize {
        self.root.as_ref().map_or(1, |node| node.lines.breaks + 1)
    }

    /// Convert a source byte boundary to a 1-based line and 0-based byte column.
    /// Traverses one tree path and binary-searches a shared leaf newline index.
    pub fn line_column(&self, offset: usize) -> Result<LineColumn, TextError> {
        if !self.boundary(offset) {
            return Err(TextError::InvalidRange);
        }
        let lines = self
            .root
            .as_ref()
            .map_or(Lines::default(), |node| prefix_lines(node, offset));
        Ok(LineColumn {
            line: lines.breaks + 1,
            column: lines.trailing,
        })
    }

    /// Resolve a human display coordinate without flattening or scanning source.
    /// Separator bytes cannot be addressed as columns beyond their line's end.
    pub fn byte_offset(&self, position: LineColumn) -> Result<usize, TextError> {
        if position.line == 0 || position.line > self.line_count() {
            return Err(TextError::InvalidPosition);
        }
        let start = if position.line == 1 {
            0
        } else {
            separator_end(self.root.as_ref().unwrap(), position.line - 1)
        };
        let offset = start
            .checked_add(position.column)
            .filter(|offset| *offset <= self.len())
            .ok_or(TextError::InvalidPosition)?;
        if self.line_column(offset).ok() != Some(position) {
            return Err(TextError::InvalidPosition);
        }
        Ok(offset)
    }

    /// Locate a non-EOF byte in O(log pieces), returning its leaf-local offset.
    fn leaf_at(&self, mut offset: usize) -> (&Piece, usize) {
        let mut node = self.root.as_deref().expect("nonempty source");
        loop {
            match &node.kind {
                Kind::Leaf(piece) => return (piece, offset),
                Kind::Branch { left, right } => {
                    if offset < left.bytes {
                        node = left;
                    } else {
                        offset -= left.bytes;
                        node = right;
                    }
                }
            }
        }
    }

    fn byte(&self, offset: usize) -> Option<u8> {
        if offset >= self.len() {
            return None;
        }
        let (piece, local) = self.leaf_at(offset);
        Some(piece.text().as_bytes()[local])
    }

    fn boundary(&self, offset: usize) -> bool {
        if offset > self.len() {
            return false;
        }
        if offset > 0 && self.byte(offset - 1) == Some(b'\r') && self.byte(offset) == Some(b'\n') {
            return false;
        }
        if offset == self.len() {
            return true;
        }
        let (piece, local) = self.leaf_at(offset);
        piece.text().is_char_boundary(local)
    }

    pub fn validate_range(&self, range: &Range<usize>) -> Result<(), TextError> {
        if range.start > range.end || !self.boundary(range.start) || !self.boundary(range.end) {
            return Err(TextError::InvalidRange);
        }
        Ok(())
    }

    pub fn read(&self, range: Range<usize>) -> Result<Cow<'_, str>, TextError> {
        self.validate_range(&range)?;
        if range.is_empty() {
            return Ok(Cow::Borrowed(""));
        }
        let (piece, local) = self.leaf_at(range.start);
        if range.len() <= piece.len() - local {
            return Ok(Cow::Borrowed(&piece.text()[local..local + range.len()]));
        }
        diagnostics::copied(range.len());
        let mut result = String::with_capacity(range.len());
        visit(self.root.as_deref().unwrap(), range, &mut |text| {
            result.push_str(text);
            Ok::<_, std::convert::Infallible>(())
        })
        .unwrap();
        Ok(Cow::Owned(result))
    }

    /// Stream exact source to a writer without allocating a flattened document.
    /// A writer error may leave a prefix written; it does not change the snapshot.
    pub fn write_to(&self, writer: &mut impl io::Write) -> io::Result<()> {
        if let Some(root) = &self.root {
            visit(root, 0..root.bytes, &mut |text| {
                writer.write_all(text.as_bytes())
            })?;
        }
        Ok(())
    }

    /// Explicit full materialization; callers should prefer bounded `read` or `write_to`.
    pub fn try_to_source(&self, max_bytes: usize) -> Result<String, TextError> {
        if self.len() > max_bytes {
            return Err(TextError::MaterializationLimit);
        }
        let mut output = String::new();
        output
            .try_reserve_exact(self.len())
            .map_err(|_| TextError::AllocationFailed)?;
        diagnostics::materialized(self.len());
        diagnostics::copied(self.len());
        if let Some(root) = &self.root {
            visit(root, 0..root.bytes, &mut |text| {
                output.push_str(text);
                Ok::<_, std::convert::Infallible>(())
            })
            .unwrap();
        }
        Ok(output)
    }

    pub fn to_source(&self) -> String {
        diagnostics::materialized(self.len());
        diagnostics::copied(self.len());
        let mut output = String::with_capacity(self.len());
        if let Some(root) = &self.root {
            visit(root, 0..root.bytes, &mut |text| {
                output.push_str(text);
                Ok::<_, std::convert::Infallible>(())
            })
            .unwrap();
        }
        output
    }

    pub fn apply(&self, splices: &[Splice]) -> Result<Self, TextError> {
        let mut edits: Vec<_> = splices.iter().collect();
        edits.sort_by_key(|s| (s.range.start, s.range.end));
        let mut expected_len = self.len();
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
        let mut remaining = self.root.clone();
        let mut output = None;
        let mut cursor = 0;
        for edit in edits {
            if edit.range.is_empty() && edit.insert.is_empty() {
                continue;
            }
            let (unchanged, tail) = split(remaining, edit.range.start - cursor);
            let (_, tail) = split(tail, edit.range.len());
            output = join(output, unchanged);
            if !edit.insert.is_empty() {
                output = join(output, from_text(&edit.insert));
            }
            remaining = tail;
            cursor = edit.range.end;
        }
        let result = Self {
            root: join(output, remaining),
        };
        debug_assert_eq!(result.len(), expected_len);
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn assert_tree(node: &Node) -> (usize, usize, usize) {
        let actual = match &node.kind {
            Kind::Leaf(piece) => {
                assert!(!piece.text().is_empty());
                (piece.len(), 1, 1)
            }
            Kind::Branch { left, right } => {
                let (lb, lp, lh) = assert_tree(left);
                let (rb, rp, rh) = assert_tree(right);
                assert!(lh.abs_diff(rh) <= 1, "unbalanced children: {lh}, {rh}");
                (lb + rb, lp + rp, 1 + lh.max(rh))
            }
        };
        assert_eq!(actual, (node.bytes, node.pieces, node.height));
        actual
    }

    fn addresses(node: &Arc<Node>, output: &mut std::collections::HashSet<usize>) {
        output.insert(Arc::as_ptr(node) as usize);
        if let Kind::Branch { left, right } = &node.kind {
            addresses(left, output);
            addresses(right, output);
        }
    }

    #[test]
    fn fragmented_edits_are_balanced_and_path_copy_only() {
        let mut source = SourceBuffer::from("");
        for _ in 0..8192 {
            source = source
                .apply(&[Splice {
                    range: source.len()..source.len(),
                    insert: "x".into(),
                }])
                .unwrap();
        }
        let root = source.root.as_ref().unwrap();
        assert_tree(root);
        assert_eq!(source.piece_count(), 8192);
        assert!(root.height <= 15);
        let mut old = std::collections::HashSet::new();
        addresses(root, &mut old);
        let changed = source
            .apply(&[Splice {
                range: 4096..4097,
                insert: "α".into(),
            }])
            .unwrap();
        assert_tree(changed.root.as_ref().unwrap());
        let mut new = std::collections::HashSet::new();
        addresses(changed.root.as_ref().unwrap(), &mut new);
        assert!(new.difference(&old).count() <= 8 * root.height + 8);
        assert!(new.intersection(&old).count() > old.len() / 2);
        assert_eq!(source.to_source(), "x".repeat(8192));
        assert_eq!(changed.read(4096..4098).unwrap(), "α");
        let unchanged = changed.apply(&[]).unwrap();
        assert!(Arc::ptr_eq(
            changed.root.as_ref().unwrap(),
            unchanged.root.as_ref().unwrap()
        ));
    }

    #[test]
    fn every_fragmented_split_rejoins_with_valid_aggregates() {
        let mut source = SourceBuffer::from("");
        for _ in 0..257 {
            source = source
                .apply(&[Splice {
                    range: source.len() / 2..source.len() / 2,
                    insert: "x".into(),
                }])
                .unwrap();
        }
        for offset in 0..=source.len() {
            let (left, right) = split(source.root.clone(), offset);
            for node in [&left, &right].into_iter().flatten() {
                assert_tree(node);
            }
            assert_eq!(left.as_ref().map_or(0, |n| n.bytes), offset);
            assert_eq!(right.as_ref().map_or(0, |n| n.bytes), source.len() - offset);
            let rejoined = SourceBuffer {
                root: join(left, right),
            };
            assert_tree(rejoined.root.as_ref().unwrap());
            assert_eq!(rejoined.to_source(), source.to_source());
        }
    }

    #[test]
    fn deleted_source_is_reclaimed_after_last_snapshot_drops() {
        let allocation: Arc<str> = Arc::from("old source");
        let weak = Arc::downgrade(&allocation);
        let source = SourceBuffer::new(allocation);
        let changed = source
            .apply(&[Splice {
                range: 0..source.len(),
                insert: "new".into(),
            }])
            .unwrap();
        assert!(weak.upgrade().is_some());
        assert_eq!(source.to_source(), "old source");
        drop(source);
        assert!(weak.upgrade().is_none());
        assert_eq!(changed.to_source(), "new");
    }

    #[test]
    fn streaming_handles_partial_writes_and_propagates_errors() {
        struct Writer {
            bytes: Vec<u8>,
            limit: usize,
        }
        impl io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.bytes.len() == self.limit {
                    return Err(io::Error::other("injected writer failure"));
                }
                let count = bytes.len().min(2).min(self.limit - self.bytes.len());
                self.bytes.extend_from_slice(&bytes[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let source = SourceBuffer::from("α text")
            .apply(&[Splice {
                range: 2..2,
                insert: "β".into(),
            }])
            .unwrap();
        let mut writer = Writer {
            bytes: Vec::new(),
            limit: usize::MAX,
        };
        source.write_to(&mut writer).unwrap();
        assert_eq!(writer.bytes, "αβ text".as_bytes());
        let mut writer = Writer {
            bytes: Vec::new(),
            limit: 3,
        };
        assert!(source.write_to(&mut writer).is_err());
        assert_eq!(writer.bytes, &"αβ text".as_bytes()[..3]);
        assert_eq!(source.to_source(), "αβ text");
    }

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
            &original.leaf_at(0).0.source,
            &changed.leaf_at(0).0.source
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
                if let Some(root) = &buffer.root { assert_tree(root); }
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
