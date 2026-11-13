//! W03 acceptance: changed-path work, incremental objects and old-root recovery.
use smd_text::{
    SourceBuffer, Splice, diagnostics,
    objects::{self, DecodeLimits, Object},
};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn changed_paths_export_incrementally_and_old_roots_stay_recoverable() {
    let mut flat = String::new();
    for marker in 0..256 {
        flat.push_str(&format!("{marker:06}"));
        flat.push_str(&"x".repeat(16_378));
    }
    let base = SourceBuffer::from(flat.as_str());
    let old = base.clone();
    let mut current = base;
    let mut store = BTreeMap::new();
    let exported = current.export_objects(&BTreeSet::new()).unwrap();
    for (id, object) in exported.objects {
        let decoded = Object::decode(&object.encode(), DecodeLimits::default()).unwrap();
        objects::insert_verified(&mut store, id, decoded).unwrap();
    }
    let old_root = exported.root;
    for inserted in ["α", "\r\n", "z", "β\n", "!", ""] {
        let (changed, work) = diagnostics::measure(|| {
            current
                .apply(&[Splice {
                    range: 0..0,
                    insert: inserted.into(),
                }])
                .unwrap()
        });
        assert!(
            work.bytes_hashed < 16_384,
            "local edit rehashed too much: {work:?}"
        );
        assert!(
            work.node_allocations < 256,
            "local edit copied too many paths: {work:?}"
        );
        assert!(work.bytes_copied <= inserted.len() as u64);
        let known = store.keys().copied().collect();
        let delta = changed.export_objects(&known).unwrap();
        assert!(delta.objects.len() < 64);
        for (id, object) in delta.objects {
            objects::insert_verified(&mut store, id, object).unwrap();
        }
        flat.insert_str(0, inserted);
        let recovered = objects::load(delta.root, &store, DecodeLimits::default()).unwrap();
        assert_eq!(recovered.try_to_source(flat.len()).unwrap(), flat);
        assert_eq!(recovered.object_root(), changed.object_root());
        current = changed;
    }
    let restored_old = objects::load(old_root, &store, DecodeLimits::default()).unwrap();
    assert_eq!(restored_old.to_source(), old.to_source());
    assert!(current.try_to_source(1).is_err());
    assert_eq!(
        current
            .export_objects(&store.keys().copied().collect())
            .unwrap()
            .objects
            .len(),
        0
    );
}
