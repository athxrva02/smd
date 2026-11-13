//! Persistent interval positions with explicit endpoint gravity.
//!
//! Span IDs are globally unique within an index. The separate persistent ID set
//! stores live membership alongside current node
//! references and stable parent IDs, resolving lazy ancestry without suffix-wide
//! rewrites. Parent records are snapshot-local and never mutate old snapshots.
//! The caller validates edits against source bytes; this index handles abstract
//! byte positions and does not itself validate UTF-8, CRLF, or document length.
//!
//! Edits invalidate spans with positive intersection with replaced bytes, point
//! spans strictly inside replacement, and spans strictly containing insertion.
//! Boundary-only touches survive. Endpoints at either replacement boundary map
//! to the start for Left gravity or the end of inserted bytes for Right gravity.
//! An inverted result is invalidated rather than silently retargeted. These are
//! positional primitives, not Markdown identity reconciliation or semantic merge.

use crate::map::PersistentMap;
use std::{fmt, ops::Range, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SpanId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gravity {
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedSpan {
    pub id: SpanId,
    pub range: Range<usize>,
    pub start_gravity: Gravity,
    pub end_gravity: Gravity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionError {
    InvalidRange,
    DuplicateId,
    MissingSpan,
    Overflow,
}

impl fmt::Display for PositionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidRange => "position range start exceeds end",
            Self::DuplicateId => "span ID is already present",
            Self::MissingSpan => "span is absent at the supplied start/ID key",
            Self::Overflow => "position transformation exceeds usize bounds",
        })
    }
}
impl std::error::Error for PositionError {}

type Link = Option<Arc<Node>>;

#[derive(Debug)]
struct Node {
    span: TrackedSpan,
    left: Link,
    right: Link,
    height: usize,
    count: usize,
    min_start: usize,
    max_start: usize,
    max_end: usize,
    // Applied to this node's span and aggregates, pending for children.
    lazy: i128,
}

fn height(root: &Link) -> usize {
    root.as_ref().map_or(0, |node| node.height)
}
fn count(root: &Link) -> usize {
    root.as_ref().map_or(0, |node| node.count)
}
fn key(span: &TrackedSpan) -> (usize, SpanId) {
    (span.range.start, span.id)
}

fn branch(left: Link, span: TrackedSpan, right: Link) -> Arc<Node> {
    let min_start = left.as_ref().map_or(span.range.start, |n| n.min_start);
    let max_start = right.as_ref().map_or(span.range.start, |n| n.max_start);
    let max_end = span
        .range
        .end
        .max(left.as_ref().map_or(0, |n| n.max_end))
        .max(right.as_ref().map_or(0, |n| n.max_end));
    crate::diagnostics::node_allocated();
    Arc::new(Node {
        height: 1 + height(&left).max(height(&right)),
        count: 1 + count(&left) + count(&right),
        min_start,
        max_start,
        max_end,
        span,
        left,
        right,
        lazy: 0,
    })
}

fn shifted_position(position: usize, delta: i128) -> Result<usize, PositionError> {
    usize::try_from(position as i128 + delta).map_err(|_| PositionError::Overflow)
}

/// One lazy root copy represents a shift of every position in a subtree.
fn shift(root: Link, delta: i128) -> Result<Link, PositionError> {
    let Some(node) = root else { return Ok(None) };
    if delta == 0 {
        return Ok(Some(node));
    }
    let min_start = shifted_position(node.min_start, delta)?;
    let max_end = shifted_position(node.max_end, delta)?;
    let mut span = node.span.clone();
    span.range =
        shifted_position(span.range.start, delta)?..shifted_position(span.range.end, delta)?;
    crate::diagnostics::node_allocated();
    Ok(Some(Arc::new(Node {
        span,
        left: node.left.clone(),
        right: node.right.clone(),
        height: node.height,
        count: node.count,
        min_start,
        max_start: shifted_position(node.max_start, delta)?,
        max_end,
        lazy: node.lazy + delta,
    })))
}

/// Push a validated ancestor shift only on a visited path. Every descendant
/// position is bounded by min_start/max_end, already checked by `shift`.
fn expose(node: &Arc<Node>) -> (Link, TrackedSpan, Link) {
    (
        shift(node.left.clone(), node.lazy).expect("validated subtree lower/upper bounds"),
        node.span.clone(),
        shift(node.right.clone(), node.lazy).expect("validated subtree lower/upper bounds"),
    )
}

fn balance(left: Link, span: TrackedSpan, right: Link) -> Arc<Node> {
    if height(&left) > height(&right) + 1 {
        let (ll, pivot, lr) = expose(left.as_ref().unwrap());
        if height(&ll) >= height(&lr) {
            branch(ll, pivot, Some(branch(lr, span, right)))
        } else {
            let (lrl, middle, lrr) = expose(lr.as_ref().unwrap());
            branch(
                Some(branch(ll, pivot, lrl)),
                middle,
                Some(branch(lrr, span, right)),
            )
        }
    } else if height(&right) > height(&left) + 1 {
        let (rl, pivot, rr) = expose(right.as_ref().unwrap());
        if height(&rr) >= height(&rl) {
            branch(Some(branch(left, span, rl)), pivot, rr)
        } else {
            let (rll, middle, rlr) = expose(rl.as_ref().unwrap());
            branch(
                Some(branch(left, span, rll)),
                middle,
                Some(branch(rlr, pivot, rr)),
            )
        }
    } else {
        branch(left, span, right)
    }
}

/// Join arbitrary-height ordered trees around one separating key.
fn join(left: Link, span: TrackedSpan, right: Link) -> Arc<Node> {
    if height(&left) > height(&right) + 1 {
        let (ll, pivot, lr) = expose(left.as_ref().unwrap());
        balance(ll, pivot, Some(join(lr, span, right)))
    } else if height(&right) > height(&left) + 1 {
        let (rl, pivot, rr) = expose(right.as_ref().unwrap());
        balance(Some(join(left, span, rl)), pivot, rr)
    } else {
        branch(left, span, right)
    }
}

fn take_min(root: &Arc<Node>) -> (TrackedSpan, Link) {
    let (left, span, right) = expose(root);
    if let Some(left) = left {
        let (first, rest) = take_min(&left);
        (first, Some(balance(rest, span, right)))
    } else {
        (span, right)
    }
}

fn concat(left: Link, right: Link) -> Link {
    match (left, right) {
        (None, other) | (other, None) => other,
        (left, Some(right)) => {
            let (first, rest) = take_min(&right);
            Some(join(left, first, rest))
        }
    }
}

fn insert(root: Link, span: TrackedSpan) -> Arc<Node> {
    let Some(root) = root else {
        return branch(None, span, None);
    };
    let (left, current, right) = expose(&root);
    if key(&span) < key(&current) {
        balance(Some(insert(left, span)), current, right)
    } else {
        balance(left, current, Some(insert(right, span)))
    }
}

fn remove(root: Link, target: (usize, SpanId)) -> (Link, bool) {
    let Some(root) = root else {
        return (None, false);
    };
    let (left, span, right) = expose(&root);
    match target.cmp(&key(&span)) {
        std::cmp::Ordering::Less => {
            let (left, found) = remove(left, target);
            (Some(balance(left, span, right)), found)
        }
        std::cmp::Ordering::Greater => {
            let (right, found) = remove(right, target);
            (Some(balance(left, span, right)), found)
        }
        std::cmp::Ordering::Equal => (concat(left, right), true),
    }
}

/// Partition by start position, retaining boundary-equal entries on the left
/// only when inclusive is true. No `bound + 1` arithmetic is needed at usize::MAX.
fn split_start(root: Link, bound: usize, inclusive: bool) -> (Link, Link) {
    let Some(root) = root else {
        return (None, None);
    };
    let (left, span, right) = expose(&root);
    if span.range.start < bound || (inclusive && span.range.start == bound) {
        let (head, tail) = split_start(right, bound, inclusive);
        (Some(join(left, span, head)), tail)
    } else {
        let (head, tail) = split_start(left, bound, inclusive);
        (head, Some(join(tail, span, right)))
    }
}

fn append_spans(root: &Link, inherited: i128, output: &mut Vec<TrackedSpan>) {
    let Some(node) = root else { return };
    append_spans(&node.left, inherited + node.lazy, output);
    let mut span = node.span.clone();
    span.range = shifted_position(span.range.start, inherited).unwrap()
        ..shifted_position(span.range.end, inherited).unwrap();
    output.push(span);
    append_spans(&node.right, inherited + node.lazy, output);
}

fn query(root: &Link, inherited: i128, range: &Range<usize>, output: &mut Vec<TrackedSpan>) {
    let Some(node) = root else { return };
    let min = shifted_position(node.min_start, inherited).unwrap();
    let max = shifted_position(node.max_end, inherited).unwrap();
    if range.is_empty() {
        if min > range.start || max < range.start {
            return;
        }
    } else if min >= range.end || max < range.start {
        return;
    }
    query(&node.left, inherited + node.lazy, range, output);
    let mut span = node.span.clone();
    span.range = shifted_position(span.range.start, inherited).unwrap()
        ..shifted_position(span.range.end, inherited).unwrap();
    let matches = if range.is_empty() {
        (span.range.start < range.start && span.range.end > range.start)
            || (span.range.is_empty() && span.range.start == range.start)
    } else if span.range.is_empty() {
        range.start <= span.range.start && span.range.start < range.end
    } else {
        span.range.start < range.end && span.range.end > range.start
    };
    if matches {
        output.push(span);
    }
    query(&node.right, inherited + node.lazy, range, output);
}

/// Rewrite only left-of-edit intervals whose end may touch the edit; an entire
/// subtree with max_end below the edit is retained without visiting children.
fn rewrite_left(
    root: Link,
    start: usize,
    inserted_end: usize,
    invalidated: &mut Vec<TrackedSpan>,
) -> Link {
    let node = root?;
    if node.max_end < start {
        return Some(node);
    }
    let (left, mut span, right) = expose(&node);
    let left = rewrite_left(left, start, inserted_end, invalidated);
    let retained = span.range.end <= start;
    if !retained {
        invalidated.push(span.clone());
    } else if span.range.end == start && span.end_gravity == Gravity::Right {
        span.range.end = inserted_end;
    }
    let right = rewrite_left(right, start, inserted_end, invalidated);
    if retained {
        Some(join(left, span, right))
    } else {
        concat(left, right)
    }
}

fn transformed_endpoint(
    position: usize,
    gravity: Gravity,
    range: &Range<usize>,
    inserted_end: usize,
    delta: i128,
) -> Result<usize, PositionError> {
    if position < range.start {
        Ok(position)
    } else if position > range.end {
        shifted_position(position, delta)
    } else {
        Ok(if gravity == Gravity::Left {
            range.start
        } else {
            inserted_end
        })
    }
}

fn from_sorted(spans: &[TrackedSpan]) -> Link {
    if spans.is_empty() {
        return None;
    }
    let middle = spans.len() / 2;
    Some(branch(
        from_sorted(&spans[..middle]),
        spans[middle].clone(),
        from_sorted(&spans[middle + 1..]),
    ))
}

#[derive(Debug, Clone)]
struct Route {
    node: Arc<Node>,
    parent: Option<SpanId>,
}

/// Repair only changed tree nodes and roots that were reparented. An unchanged
/// subtree root has the same Arc as its old routing record, so its descendants
/// need no visits. Stable span IDs serve as node identities through rotations.
fn repair_routes(
    root: &Link,
    parent: Option<SpanId>,
    previous: &PersistentMap<SpanId, Route>,
    routes: &mut PersistentMap<SpanId, Route>,
    visited: &mut usize,
) {
    let Some(node) = root else {
        return;
    };
    *visited += 1;
    let old = previous.get(&node.span.id);
    let unchanged = old.is_some_and(|old| Arc::ptr_eq(&old.node, node));
    if !unchanged || old.unwrap().parent != parent {
        *routes = routes.insert(
            node.span.id,
            Route {
                node: node.clone(),
                parent,
            },
        );
    }
    if unchanged {
        return;
    }
    repair_routes(&node.left, Some(node.span.id), previous, routes, visited);
    repair_routes(&node.right, Some(node.span.id), previous, routes, visited);
}

/// An immutable interval index. Ordinary insert/remove path-copy O(log N) nodes;
/// a suffix shift is represented by one lazy subtree root. Edit work also covers
/// affected/touching spans and their O(M log N) membership removals. Enumerating
/// results necessarily costs O(output size). Stable-ID lookup follows O(log N)
/// ancestors with O(log N) routing-map lookups, for O(log² N) total lookup work.
/// Routing maintenance costs O(C log N) for C new/reparented path nodes.
#[derive(Debug, Clone)]
pub struct SpanIndex {
    root: Link,
    routes: PersistentMap<SpanId, Route>,
    route_visits: usize,
}

impl Default for SpanIndex {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct SpanEdit {
    pub index: SpanIndex,
    /// Original, pre-edit spans, ordered by their old `(start, id)` key.
    pub invalidated: Vec<TrackedSpan>,
}

impl SpanIndex {
    pub fn new() -> Self {
        Self {
            root: None,
            routes: PersistentMap::new(),
            route_visits: 0,
        }
    }
    pub fn len(&self) -> usize {
        count(&self.root)
    }
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub fn insert(&self, span: TrackedSpan) -> Result<Self, PositionError> {
        if span.range.start > span.range.end {
            return Err(PositionError::InvalidRange);
        }
        if self.routes.get(&span.id).is_some() {
            return Err(PositionError::DuplicateId);
        }
        let root = Some(insert(self.root.clone(), span));
        Ok(self.with_routes(root, &[]))
    }

    /// Missing IDs or incorrect current starts return `MissingSpan` atomically.
    pub fn remove(&self, start: usize, id: SpanId) -> Result<Self, PositionError> {
        let (root, found) = remove(self.root.clone(), (start, id));
        if !found {
            return Err(PositionError::MissingSpan);
        }
        Ok(self.with_routes(root, &[id]))
    }

    fn with_routes(&self, root: Link, removed: &[SpanId]) -> Self {
        let mut routes = self.routes.clone();
        for id in removed {
            routes = routes.remove(id);
        }
        let mut route_visits = 0;
        repair_routes(&root, None, &self.routes, &mut routes, &mut route_visits);
        debug_assert_eq!(count(&root), routes.len());
        Self {
            root,
            routes,
            route_visits,
        }
    }

    /// Number of span nodes examined while repairing the most recent update's
    /// routing map. This excludes map-node allocation and invalidation visits.
    pub fn routing_visits(&self) -> usize {
        self.route_visits
    }

    fn resolve(&self, id: SpanId) -> (Option<TrackedSpan>, usize) {
        let Some(route) = self.routes.get(&id) else {
            return (None, 0);
        };
        let mut current = route.parent;
        let mut inherited = 0;
        let mut steps = 1;
        while let Some(parent) = current {
            let route = self
                .routes
                .get(&parent)
                .expect("current snapshot parent exists");
            inherited += route.node.lazy;
            current = route.parent;
            steps += 1;
            debug_assert!(steps <= height(&self.root));
        }
        let mut span = route.node.span.clone();
        span.range = shifted_position(span.range.start, inherited).unwrap()
            ..shifted_position(span.range.end, inherited).unwrap();
        (Some(span), steps)
    }

    /// Resolve a live stable ID through this snapshot's lazy ancestry, in
    /// O(log² N) work. Removed or invalidated IDs return None.
    pub fn get(&self, id: SpanId) -> Option<TrackedSpan> {
        self.resolve(id).0
    }

    /// Remove by stable ID without requiring its shifted current start.
    pub fn remove_id(&self, id: SpanId) -> Result<Self, PositionError> {
        let span = self.get(id).ok_or(PositionError::MissingSpan)?;
        self.remove(span.range.start, id)
    }

    pub fn spans(&self) -> Vec<TrackedSpan> {
        let mut output = Vec::with_capacity(self.len());
        append_spans(&self.root, 0, &mut output);
        output
    }

    /// Nonempty half-open queries include positive intersections and point spans
    /// inside `[start,end)`. An empty point query returns strictly containing
    /// intervals and exact point spans, excluding endpoint-only touches.
    pub fn overlaps(&self, range: Range<usize>) -> Result<Vec<TrackedSpan>, PositionError> {
        if range.start > range.end {
            return Err(PositionError::InvalidRange);
        }
        let mut output = Vec::new();
        query(&self.root, 0, &range, &mut output);
        Ok(output)
    }

    /// Apply one original-coordinate replacement. This never changes `self`.
    /// Old snapshots retain their original positions and IDs. A zero-byte edit
    /// with no insertion is a no-op, including at an abstract position beyond
    /// all indexed spans; callers separately validate source bounds.
    pub fn apply_edit(
        &self,
        range: Range<usize>,
        inserted_len: usize,
    ) -> Result<SpanEdit, PositionError> {
        if range.start > range.end {
            return Err(PositionError::InvalidRange);
        }
        let inserted_end = range
            .start
            .checked_add(inserted_len)
            .ok_or(PositionError::Overflow)?;
        if range.is_empty() && inserted_len == 0 {
            let mut index = self.clone();
            index.route_visits = 0;
            return Ok(SpanEdit {
                index,
                invalidated: Vec::new(),
            });
        }
        let delta = inserted_len as i128 - range.len() as i128;
        let (left, rest) = split_start(self.root.clone(), range.start, false);
        let (middle, suffix) = split_start(rest, range.end, true);
        let mut invalidated = Vec::new();
        let left = rewrite_left(left, range.start, inserted_end, &mut invalidated);
        let mut middle_spans = Vec::with_capacity(count(&middle));
        append_spans(&middle, 0, &mut middle_spans);
        let mut retained = Vec::new();
        for mut span in middle_spans {
            let intersects = if range.is_empty() {
                span.range.start < range.start && span.range.end > range.start
            } else {
                (span.range.start < range.end && span.range.end > range.start)
                    || (span.range.is_empty()
                        && range.start < span.range.start
                        && span.range.start < range.end)
            };
            if intersects {
                invalidated.push(span);
                continue;
            }
            let original = span.clone();
            span.range = transformed_endpoint(
                span.range.start,
                span.start_gravity,
                &range,
                inserted_end,
                delta,
            )?
                ..transformed_endpoint(
                    span.range.end,
                    span.end_gravity,
                    &range,
                    inserted_end,
                    delta,
                )?;
            if span.range.start > span.range.end {
                invalidated.push(original);
            } else {
                retained.push(span);
            }
        }
        retained.sort_by_key(key);
        // A single validated lazy shift covers the unaffected suffix.
        let suffix = shift(suffix, delta)?;
        let root = concat(concat(left, from_sorted(&retained)), suffix);
        invalidated.sort_by_key(key);
        let removed: Vec<_> = invalidated.iter().map(|span| span.id).collect();
        let index = self.with_routes(root, &removed);
        debug_assert_eq!(index.len(), index.routes.len());
        Ok(SpanEdit { index, invalidated })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn span(id: u64, start: usize, end: usize) -> TrackedSpan {
        TrackedSpan {
            id: SpanId(id),
            range: start..end,
            start_gravity: Gravity::Right,
            end_gravity: Gravity::Left,
        }
    }

    fn validate(root: &Link, inherited: i128) -> (usize, usize, Vec<TrackedSpan>) {
        let Some(node) = root else {
            return (0, 0, Vec::new());
        };
        let (lh, lc, mut left) = validate(&node.left, inherited + node.lazy);
        let (rh, rc, right) = validate(&node.right, inherited + node.lazy);
        assert!(lh.abs_diff(rh) <= 1);
        assert_eq!(node.height, 1 + lh.max(rh));
        assert_eq!(node.count, 1 + lc + rc);
        let mut current = node.span.clone();
        current.range = shifted_position(current.range.start, inherited).unwrap()
            ..shifted_position(current.range.end, inherited).unwrap();
        if let Some(last) = left.last() {
            assert!(key(last) < key(&current));
        }
        if let Some(first) = right.first() {
            assert!(key(&current) < key(first));
        }
        left.push(current);
        left.extend(right);
        assert_eq!(
            shifted_position(node.min_start, inherited).unwrap(),
            left.first().unwrap().range.start
        );
        assert_eq!(
            shifted_position(node.max_start, inherited).unwrap(),
            left.last().unwrap().range.start
        );
        assert_eq!(
            shifted_position(node.max_end, inherited).unwrap(),
            left.iter().map(|span| span.range.end).max().unwrap()
        );
        (node.height, node.count, left)
    }

    fn addresses(root: &Link, output: &mut HashSet<*const Node>) {
        if let Some(node) = root {
            output.insert(Arc::as_ptr(node));
            addresses(&node.left, output);
            addresses(&node.right, output);
        }
    }

    proptest::proptest! {
        #[test]
        fn randomized_edits_preserve_lazy_avl_metadata(
            entries in proptest::collection::vec((0usize..256, 0usize..32, proptest::bool::ANY, proptest::bool::ANY), 0..128),
            edits in proptest::collection::vec((0usize..512, 0usize..4, 0usize..16), 0..64),
        ) {
            let mut index = SpanIndex::new();
            for (id, (start, length, start_right, end_right)) in entries.into_iter().enumerate() {
                index = index.insert(TrackedSpan {
                    id: SpanId(id as u64),
                    range: start..start + length,
                    start_gravity: if start_right { Gravity::Right } else { Gravity::Left },
                    end_gravity: if end_right { Gravity::Right } else { Gravity::Left },
                }).unwrap();
            }
            validate(&index.root, 0);
            for (start, removed, inserted) in edits {
                let previous = index.clone();
                let original = previous.spans();
                index = index.apply_edit(start..start + removed, inserted).unwrap().index;
                let (_, actual_count, actual) = validate(&index.root, 0);
                proptest::prop_assert_eq!(actual_count, index.routes.len());
                proptest::prop_assert_eq!(actual, index.spans());
                proptest::prop_assert_eq!(previous.spans(), original);
                for span in index.spans() { proptest::prop_assert!(index.routes.get(&span.id).is_some()); }
            }
        }
    }

    #[test]
    fn routing_lookup_steps_are_bounded_and_retired_nodes_reclaim() {
        let mut original = SpanIndex::new();
        for id in 0..4096 {
            original = original
                .insert(span(id, id as usize * 4 + 2, id as usize * 4 + 3))
                .unwrap();
        }
        let old_root = Arc::downgrade(original.root.as_ref().unwrap());
        let shifted = original.apply_edit(0..0, 8).unwrap().index;
        assert!(shifted.routing_visits() < 12 * height(&original.root));
        for id in 0..4096 {
            let (found, steps) = shifted.resolve(SpanId(id));
            assert!(steps <= height(&shifted.root));
            assert_eq!(found.unwrap().range.start, id as usize * 4 + 10);
        }
        // No routing value in the new index retains an obsolete root whose
        // span/lazy value was changed. Arc ancestry would make this fail.
        drop(original);
        assert!(old_root.upgrade().is_none());
        let first = shifted.get(SpanId(0)).unwrap();
        let old_node = Arc::downgrade(&shifted.routes.get(&first.id).unwrap().node);
        let removed = shifted.remove_id(first.id).unwrap();
        assert!(old_node.upgrade().is_some());
        drop(shifted);
        assert!(old_node.upgrade().is_none());
        assert!(removed.get(first.id).is_none());
    }

    #[test]
    fn suffix_shifts_share_subtrees_and_keep_snapshot_positions() {
        let mut original = SpanIndex::new();
        for id in 0..4096 {
            original = original
                .insert(span(id, id as usize * 4, id as usize * 4 + 2))
                .unwrap();
        }
        let before = original.spans();
        let edited = original.apply_edit(1..1, 3).unwrap();
        assert_eq!(edited.invalidated, vec![span(0, 0, 2)]);
        let (_, _, actual) = validate(&edited.index.root, 0);
        assert_eq!(actual, edited.index.spans());
        assert_eq!(original.spans(), before);
        let mut old_nodes = HashSet::new();
        let mut new_nodes = HashSet::new();
        addresses(&original.root, &mut old_nodes);
        addresses(&edited.index.root, &mut new_nodes);
        assert!(new_nodes.difference(&old_nodes).count() <= 12 * height(&original.root));
        assert!(new_nodes.intersection(&old_nodes).count() > 3800);
        for span in edited.index.spans() {
            let old = &before[span.id.0 as usize];
            assert_eq!(span.range, old.range.start + 3..old.range.end + 3);
        }
    }

    #[test]
    fn mixed_insertions_removals_and_gravity_reordering_preserve_invariants() {
        let mut index = SpanIndex::new();
        for id in 0..256 {
            let mut item = span(id, (id as usize * 53) % 257, (id as usize * 53) % 257 + 1);
            if id % 2 == 0 {
                item.start_gravity = Gravity::Left;
            }
            index = index.insert(item).unwrap();
        }
        for iteration in 0..128 {
            let at = iteration * 2;
            let result = index
                .apply_edit(at..at + iteration % 3, iteration % 5)
                .unwrap();
            validate(&result.index.root, 0);
            assert_eq!(result.index.routes.len(), result.index.len());
            index = result.index;
            if let Some(first) = index.spans().first() {
                index = index.remove(first.range.start, first.id).unwrap();
                validate(&index.root, 0);
            }
        }
    }
}
