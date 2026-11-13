//! Immutable ordered map for identity metadata.
//!
//! Updates copy O(log N) AVL nodes and share both untouched subtrees and entry
//! allocations. Keys and values do not need `Clone`. This is an in-memory
//! primitive, not a durable encoding or an engine identity-reconciliation policy.
use std::{cmp::Ordering, sync::Arc};

type Link<K, V> = Option<Arc<Node<K, V>>>;
type Entry<K, V> = Arc<(K, V)>;

#[derive(Debug)]
struct Node<K, V> {
    entry: Entry<K, V>,
    left: Link<K, V>,
    right: Link<K, V>,
    height: usize,
    len: usize,
}

fn height<K, V>(node: &Link<K, V>) -> usize {
    node.as_ref().map_or(0, |node| node.height)
}
fn len<K, V>(node: &Link<K, V>) -> usize {
    node.as_ref().map_or(0, |node| node.len)
}

impl<K, V> Node<K, V> {
    fn new(entry: Entry<K, V>, left: Link<K, V>, right: Link<K, V>) -> Arc<Self> {
        crate::diagnostics::node_allocated();
        Arc::new(Self {
            height: 1 + height(&left).max(height(&right)),
            len: 1 + len(&left) + len(&right),
            entry,
            left,
            right,
        })
    }

    fn balanced(entry: Entry<K, V>, left: Link<K, V>, right: Link<K, V>) -> Arc<Self> {
        if height(&left) > height(&right) + 1 {
            let pivot = left.as_ref().unwrap();
            if height(&pivot.left) >= height(&pivot.right) {
                Self::new(
                    pivot.entry.clone(),
                    pivot.left.clone(),
                    Some(Self::new(entry, pivot.right.clone(), right)),
                )
            } else {
                let middle = pivot.right.as_ref().unwrap();
                Self::new(
                    middle.entry.clone(),
                    Some(Self::new(
                        pivot.entry.clone(),
                        pivot.left.clone(),
                        middle.left.clone(),
                    )),
                    Some(Self::new(entry, middle.right.clone(), right)),
                )
            }
        } else if height(&right) > height(&left) + 1 {
            let pivot = right.as_ref().unwrap();
            if height(&pivot.right) >= height(&pivot.left) {
                Self::new(
                    pivot.entry.clone(),
                    Some(Self::new(entry, left, pivot.left.clone())),
                    pivot.right.clone(),
                )
            } else {
                let middle = pivot.left.as_ref().unwrap();
                Self::new(
                    middle.entry.clone(),
                    Some(Self::new(entry, left, middle.left.clone())),
                    Some(Self::new(
                        pivot.entry.clone(),
                        middle.right.clone(),
                        pivot.right.clone(),
                    )),
                )
            }
        } else {
            Self::new(entry, left, right)
        }
    }
}

fn insert<K: Ord, V>(node: &Link<K, V>, entry: Entry<K, V>) -> Arc<Node<K, V>> {
    let Some(node) = node else {
        return Node::new(entry, None, None);
    };
    match entry.0.cmp(&node.entry.0) {
        Ordering::Less => Node::balanced(
            node.entry.clone(),
            Some(insert(&node.left, entry)),
            node.right.clone(),
        ),
        Ordering::Greater => Node::balanced(
            node.entry.clone(),
            node.left.clone(),
            Some(insert(&node.right, entry)),
        ),
        Ordering::Equal => Node::new(entry, node.left.clone(), node.right.clone()),
    }
}

fn take_first<K, V>(node: &Arc<Node<K, V>>) -> (Entry<K, V>, Link<K, V>) {
    if let Some(left) = &node.left {
        let (entry, remaining) = take_first(left);
        (
            entry,
            Some(Node::balanced(
                node.entry.clone(),
                remaining,
                node.right.clone(),
            )),
        )
    } else {
        (node.entry.clone(), node.right.clone())
    }
}

fn remove<K: Ord, V>(root: &Link<K, V>, key: &K) -> (Link<K, V>, bool) {
    let Some(node) = root else {
        return (None, false);
    };
    match key.cmp(&node.entry.0) {
        Ordering::Less => {
            let (left, changed) = remove(&node.left, key);
            if !changed {
                return (root.clone(), false);
            }
            (
                Some(Node::balanced(node.entry.clone(), left, node.right.clone())),
                true,
            )
        }
        Ordering::Greater => {
            let (right, changed) = remove(&node.right, key);
            if !changed {
                return (root.clone(), false);
            }
            (
                Some(Node::balanced(node.entry.clone(), node.left.clone(), right)),
                true,
            )
        }
        Ordering::Equal => match (&node.left, &node.right) {
            (None, _) => (node.right.clone(), true),
            (_, None) => (node.left.clone(), true),
            (Some(_), Some(right)) => {
                let (entry, remaining) = take_first(right);
                (
                    Some(Node::balanced(entry, node.left.clone(), remaining)),
                    true,
                )
            }
        },
    }
}

#[derive(Debug)]
pub struct PersistentMap<K, V> {
    root: Link<K, V>,
}

impl<K, V> Clone for PersistentMap<K, V> {
    fn clone(&self) -> Self {
        Self {
            root: self.root.clone(),
        }
    }
}
impl<K, V> Default for PersistentMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}
impl<K, V> PersistentMap<K, V> {
    pub const fn new() -> Self {
        Self { root: None }
    }
    pub fn len(&self) -> usize {
        len(&self.root)
    }
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }
    /// In-order traversal, O(log N) auxiliary storage and O(N) total work.
    pub fn iter(&self) -> Iter<'_, K, V> {
        let mut iter = Iter {
            pending: Vec::new(),
            remaining: self.len(),
        };
        iter.push_left(self.root.as_deref());
        iter
    }
}
impl<K: Ord, V> PersistentMap<K, V> {
    pub fn get(&self, key: &K) -> Option<&V> {
        let mut node = self.root.as_deref();
        while let Some(current) = node {
            match key.cmp(&current.entry.0) {
                Ordering::Less => node = current.left.as_deref(),
                Ordering::Greater => node = current.right.as_deref(),
                Ordering::Equal => return Some(&current.entry.1),
            }
        }
        None
    }
    /// Insert or replace one entry; the old map and its values remain readable.
    pub fn insert(&self, key: K, value: V) -> Self {
        crate::diagnostics::entry_allocated();
        Self {
            root: Some(insert(&self.root, Arc::new((key, value)))),
        }
    }
    /// Missing keys retain the original root without allocating tree nodes.
    pub fn remove(&self, key: &K) -> Self {
        Self {
            root: remove(&self.root, key).0,
        }
    }
}

pub struct Iter<'a, K, V> {
    pending: Vec<&'a Node<K, V>>,
    remaining: usize,
}
impl<'a, K, V> Iter<'a, K, V> {
    fn push_left(&mut self, mut node: Option<&'a Node<K, V>>) {
        while let Some(current) = node {
            self.pending.push(current);
            node = current.left.as_deref();
        }
    }
}
impl<'a, K, V> Iterator for Iter<'a, K, V> {
    type Item = (&'a K, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        let node = self.pending.pop()?;
        self.push_left(node.right.as_deref());
        self.remaining -= 1;
        Some((&node.entry.0, &node.entry.1))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}
impl<K, V> ExactSizeIterator for Iter<'_, K, V> {}
impl<K, V> std::iter::FusedIterator for Iter<'_, K, V> {}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;

    fn validate(
        node: &Link<usize, usize>,
        low: Option<usize>,
        high: Option<usize>,
    ) -> (usize, usize) {
        let Some(node) = node else {
            return (0, 0);
        };
        assert!(low.is_none_or(|low| low < node.entry.0));
        assert!(high.is_none_or(|high| node.entry.0 < high));
        let (lh, ll) = validate(&node.left, low, Some(node.entry.0));
        let (rh, rl) = validate(&node.right, Some(node.entry.0), high);
        assert!(lh.abs_diff(rh) <= 1);
        assert_eq!(node.height, 1 + lh.max(rh));
        assert_eq!(node.len, 1 + ll + rl);
        (node.height, node.len)
    }

    fn addresses(node: &Link<usize, usize>, output: &mut HashSet<*const Node<usize, usize>>) {
        if let Some(node) = node {
            output.insert(Arc::as_ptr(node));
            addresses(&node.left, output);
            addresses(&node.right, output);
        }
    }

    #[test]
    fn large_map_updates_share_subtrees_and_entries() {
        let mut map = PersistentMap::new();
        for key in 0..8192 {
            map = map.insert(key, key);
        }
        let (height, count) = validate(&map.root, None, None);
        assert_eq!(count, 8192);
        assert!(height <= 15);
        let mut old = HashSet::new();
        addresses(&map.root, &mut old);
        for changed in [map.insert(4000, 99), map.remove(&4000)] {
            validate(&changed.root, None, None);
            let mut new = HashSet::new();
            addresses(&changed.root, &mut new);
            assert!(new.difference(&old).count() <= 4 * height + 4);
            assert!(new.intersection(&old).count() > old.len() / 2);
            assert!(std::ptr::eq(map.get(&0).unwrap(), changed.get(&0).unwrap()));
            assert_eq!(map.get(&4000), Some(&4000));
        }
        let unchanged = map.remove(&99999);
        assert!(Arc::ptr_eq(
            map.root.as_ref().unwrap(),
            unchanged.root.as_ref().unwrap()
        ));
    }

    proptest! {
        #[test]
        fn mixed_updates_preserve_avl_invariants(operations in prop::collection::vec((0usize..64, any::<bool>()), 0..128)) {
            let mut map = PersistentMap::new();
            for (key, deleting) in operations {
                let old = map.clone();
                map = if deleting { map.remove(&key) } else { map.insert(key, key) };
                validate(&map.root, None, None);
                validate(&old.root, None, None);
            }
        }
    }
}
