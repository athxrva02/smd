//! Public persistent-map behavior compared with the standard ordered map.
use proptest::prelude::*;
use smd_text::map::PersistentMap;
use std::{cell::Cell, collections::BTreeMap, rc::Rc};

fn contents(map: &PersistentMap<u16, i32>) -> Vec<(u16, i32)> {
    map.iter().map(|(key, value)| (*key, *value)).collect()
}

#[test]
fn replacement_and_removal_keep_old_maps_and_share_unchanged_values() {
    let original = PersistentMap::new()
        .insert(2, String::from("two"))
        .insert(1, String::from("one"))
        .insert(3, String::from("three"));
    let changed = original.insert(2, String::from("changed"));
    assert_eq!(original.get(&2).unwrap(), "two");
    assert_eq!(changed.get(&2).unwrap(), "changed");
    assert!(std::ptr::eq(
        original.get(&1).unwrap(),
        changed.get(&1).unwrap()
    ));
    let removed = changed.remove(&2);
    assert_eq!(removed.len(), 2);
    assert!(removed.get(&2).is_none());
    assert_eq!(changed.len(), 3);
    let missing = removed.remove(&999);
    assert!(std::ptr::eq(
        removed.get(&1).unwrap(),
        missing.get(&1).unwrap()
    ));
}

#[test]
fn map_and_snapshot_clone_do_not_require_cloneable_entries() {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct Key(u32);
    struct Value(String);
    let original = PersistentMap::new().insert(Key(1), Value("retained".into()));
    let snapshot = original.clone();
    let changed = original.insert(Key(2), Value("new".into())).remove(&Key(1));
    assert_eq!(snapshot.get(&Key(1)).unwrap().0, "retained");
    assert_eq!(changed.get(&Key(2)).unwrap().0, "new");
    assert!(changed.get(&Key(1)).is_none());
}

#[test]
fn iterator_has_exact_remaining_length_and_stays_exhausted() {
    let mut map = PersistentMap::default();
    for key in [5, 1, 3, 2, 4] {
        map = map.insert(key, key * 10);
    }
    let mut iter = map.iter();
    for key in 1..=5 {
        assert_eq!(iter.len(), 6 - key);
        assert_eq!(iter.size_hint(), (6 - key, Some(6 - key)));
        assert_eq!(iter.next(), Some((&key, &(key * 10))));
    }
    assert_eq!(iter.len(), 0);
    assert_eq!(iter.next(), None);
    assert_eq!(iter.next(), None);
    assert_eq!(PersistentMap::<u8, u8>::new().iter().next(), None);
}

#[test]
fn removed_values_are_reclaimed_after_last_retaining_snapshot() {
    struct Value(Rc<Cell<usize>>);
    impl Drop for Value {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let drops = Rc::new(Cell::new(0));
    let map = PersistentMap::new().insert(1, Value(drops.clone()));
    let snapshot = map.clone();
    let removed = map.remove(&1);
    assert!(removed.is_empty());
    drop(map);
    assert_eq!(drops.get(), 0);
    drop(snapshot);
    assert_eq!(drops.get(), 1);
}

#[test]
fn ascending_keys_and_permuted_deletions_match_ordered_reference() {
    let mut map = PersistentMap::new();
    let mut reference = BTreeMap::new();
    for key in 0..4096u16 {
        map = map.insert(key, i32::from(key));
        reference.insert(key, i32::from(key));
    }
    let original = map.clone();
    for step in 0..4096u16 {
        let key = ((u32::from(step) * 7919) % 4096) as u16;
        map = map.remove(&key);
        reference.remove(&key);
        assert_eq!(map.len(), reference.len());
        if step % 127 == 0 {
            assert_eq!(
                contents(&map),
                reference.iter().map(|(k, v)| (*k, *v)).collect::<Vec<_>>()
            );
        }
    }
    assert!(map.is_empty());
    assert_eq!(original.len(), 4096);
    assert_eq!(original.get(&2048), Some(&2048));
}

proptest! {
    #[test]
    fn random_updates_match_btree_with_retained_snapshots(
        operations in prop::collection::vec((0..3u8, 0..256u16, any::<i32>()), 0..256),
    ) {
        let mut map = PersistentMap::new();
        let mut reference = BTreeMap::new();
        for (operation, key, value) in operations {
            let before = map.clone();
            let previous = reference.clone();
            match operation {
                0 => { map = map.insert(key, value); reference.insert(key, value); }
                1 => { map = map.remove(&key); reference.remove(&key); }
                _ => prop_assert_eq!(map.get(&key), reference.get(&key)),
            }
            prop_assert_eq!(map.len(), reference.len());
            prop_assert_eq!(map.is_empty(), reference.is_empty());
            prop_assert_eq!(contents(&map), reference.iter().map(|(k,v)| (*k,*v)).collect::<Vec<_>>());
            prop_assert_eq!(contents(&before), previous.iter().map(|(k,v)| (*k,*v)).collect::<Vec<_>>());
        }
    }
}
