use proptest::prelude::*;
use smd_text::{
    SourceBuffer, Splice,
    objects::{self, DecodeLimits, Object, ObjectError},
};
use std::collections::{BTreeMap, BTreeSet};

fn roundtrip(source: &SourceBuffer) -> (objects::ObjectId, BTreeMap<objects::ObjectId, Object>) {
    let exported = source.export_objects(&BTreeSet::new()).unwrap();
    let mut stored = BTreeMap::new();
    for (id, object) in exported.objects {
        let decoded = Object::decode(&object.encode(), DecodeLimits::default()).unwrap();
        assert_eq!(decoded, object);
        objects::insert_verified(&mut stored, id, decoded).unwrap();
    }
    let loaded = objects::load(exported.root, &stored, DecodeLimits::default()).unwrap();
    assert_eq!(loaded.to_source(), source.to_source());
    assert_eq!(loaded.object_root(), exported.root);
    assert_eq!(loaded.line_count(), source.line_count());
    (exported.root, stored)
}

#[test]
fn exact_roundtrips_empty_unicode_and_multiple_chunks_are_deterministic() {
    for text in [
        String::new(),
        "é\r\nα\nb\rc".into(),
        "# α\r\n".repeat(10000),
    ] {
        let source = SourceBuffer::from(text.as_str());
        let (root, objects) = roundtrip(&source);
        assert_eq!(source.object_root(), source.root_hash());
        assert_eq!(
            source.export_objects(&BTreeSet::new()).unwrap().objects,
            objects
        );
        assert!(
            source
                .export_objects(&objects.keys().copied().collect())
                .unwrap()
                .objects
                .is_empty()
        );
        let mut bad = objects.clone();
        bad.get_mut(&root).unwrap().version = 999;
        assert!(objects::load(root, &bad, DecodeLimits::default()).is_err());
    }
}

#[test]
fn incremental_export_prunes_verified_old_subtrees_and_reloads_new_snapshot() {
    let old = SourceBuffer::from("x\n".repeat(200000).as_str());
    let (_, mut store) = roundtrip(&old);
    let changed = old
        .apply(&[Splice {
            range: 100..101,
            insert: "é".into(),
        }])
        .unwrap();
    let incremental = changed
        .export_objects(&store.keys().copied().collect())
        .unwrap();
    assert!(incremental.objects.len() < 40);
    for (id, object) in incremental.objects {
        objects::insert_verified(&mut store, id, object).unwrap();
    }
    let loaded = objects::load(incremental.root, &store, DecodeLimits::default()).unwrap();
    assert_eq!(loaded.to_source(), changed.to_source());
    assert_eq!(old.read(100..101).unwrap(), "x");
}

#[test]
fn corrupt_payload_missing_references_wrong_kinds_and_quotas_reject() {
    let source = SourceBuffer::from("one\r\ntwo");
    let (root, store) = roundtrip(&source);
    let mut bad = store.clone();
    bad.get_mut(&root).unwrap().payload[0] ^= 1;
    assert_eq!(
        objects::load(root, &bad, DecodeLimits::default()).unwrap_err(),
        ObjectError::HashMismatch
    );
    let mut missing = store.clone();
    let chunk = *store.iter().find(|(_, o)| o.kind == 1).unwrap().0;
    missing.remove(&chunk);
    assert_eq!(
        objects::load(root, &missing, DecodeLimits::default()).unwrap_err(),
        ObjectError::MissingObject
    );
    assert_eq!(
        objects::load(chunk, &store, DecodeLimits::default()).unwrap_err(),
        ObjectError::WrongKind
    );
    let mut malformed = store[&root].clone();
    malformed.payload[48..56].copy_from_slice(&999u64.to_le_bytes());
    let id = malformed.id();
    let mut bad = store.clone();
    bad.insert(id, malformed);
    assert!(objects::load(id, &bad, DecodeLimits::default()).is_err());
    for limits in [
        DecodeLimits {
            max_objects: 0,
            ..DecodeLimits::default()
        },
        DecodeLimits {
            max_source_bytes: 2,
            ..DecodeLimits::default()
        },
        DecodeLimits {
            max_total_payload: 1,
            ..DecodeLimits::default()
        },
        DecodeLimits {
            max_depth: 0,
            ..DecodeLimits::default()
        },
    ] {
        assert!(objects::load(root, &store, limits).is_err());
    }
    let mut target = store.clone();
    assert_eq!(
        objects::insert_verified(
            &mut target,
            root,
            Object {
                kind: 0,
                version: 1,
                payload: Vec::new()
            }
        ),
        Err(ObjectError::HashMismatch)
    );
    assert_eq!(target, store);
}

#[test]
fn headers_and_raw_utf8_and_slice_boundaries_are_validated_before_loading() {
    let object = Object {
        kind: 1,
        version: 1,
        payload: vec![b'x'; 65537],
    };
    let limits = DecodeLimits {
        max_chunk_bytes: usize::MAX,
        ..DecodeLimits::default()
    };
    assert_eq!(
        Object::decode(&object.encode(), limits),
        Err(ObjectError::LimitExceeded)
    );
    let mut header = Object {
        kind: 1,
        version: 1,
        payload: vec![b'x'],
    }
    .encode();
    header[10..18].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(Object::decode(&header, DecodeLimits::default()).is_err());
    let (root, mut store) = roundtrip(&SourceBuffer::from("é"));
    let mut leaf = store[&root].clone();
    leaf.payload[32..40].copy_from_slice(&1u64.to_le_bytes());
    leaf.payload[48..56].copy_from_slice(&1u64.to_le_bytes());
    let id = leaf.id();
    store.insert(id, leaf);
    assert_eq!(
        objects::load(id, &store, DecodeLimits::default()).unwrap_err(),
        ObjectError::InvalidSource
    );
    let bad_chunk = Object {
        kind: 1,
        version: 1,
        payload: vec![255],
    };
    let chunk_id = bad_chunk.id();
    store.insert(chunk_id, bad_chunk);
    let mut leaf = store[&root].clone();
    leaf.payload[..32].copy_from_slice(&chunk_id);
    leaf.payload[40..48].copy_from_slice(&1u64.to_le_bytes());
    leaf.payload[48..56].copy_from_slice(&1u64.to_le_bytes());
    let id = leaf.id();
    store.insert(id, leaf);
    assert_eq!(
        objects::load(id, &store, DecodeLimits::default()).unwrap_err(),
        ObjectError::InvalidSource
    );
}

#[test]
fn repeated_subtree_logical_size_and_depth_are_bounded() {
    let (leaf, mut store) = roundtrip(&SourceBuffer::from("x"));
    let mut payload = Vec::new();
    payload.extend_from_slice(&leaf);
    payload.extend_from_slice(&leaf);
    for number in [2u64, 0, 2, 2, 2] {
        payload.extend_from_slice(&number.to_le_bytes());
    }
    let branch = Object {
        kind: 3,
        version: 1,
        payload,
    };
    let root = branch.id();
    store.insert(root, branch);
    assert_eq!(
        objects::load(root, &store, DecodeLimits::default())
            .unwrap()
            .to_source(),
        "xx"
    );
    assert!(
        objects::load(
            root,
            &store,
            DecodeLimits {
                max_source_bytes: 1,
                ..DecodeLimits::default()
            }
        )
        .is_err()
    );
    assert!(
        objects::load(
            root,
            &store,
            DecodeLimits {
                max_depth: 1,
                ..DecodeLimits::default()
            }
        )
        .is_err()
    );
}

proptest! {
    #[test]
    fn arbitrary_object_bytes_never_panic(bytes in prop::collection::vec(any::<u8>(),0..512)) {
        let _=Object::decode(&bytes,DecodeLimits::default());
    }
    #[test]
    fn unicode_edit_graphs_roundtrip(chars in prop::collection::vec(any::<char>(),0..100),replacement in prop::collection::vec(any::<char>(),0..50)) {
        let text:String=chars.into_iter().collect();let replacement:String=replacement.into_iter().collect();
        let source=SourceBuffer::from(text.as_str());roundtrip(&source);
        let changed=source.apply(&[Splice{range:0..source.len(),insert:replacement}]).unwrap();roundtrip(&changed);
    }
}

#[test]
fn every_truncated_envelope_and_extra_trailing_byte_is_rejected() {
    for source in [SourceBuffer::from(""), SourceBuffer::from("é\r\nx")] {
        let exported = source.export_objects(&BTreeSet::new()).unwrap();
        for object in exported.objects.values() {
            let encoded = object.encode();
            for size in 0..encoded.len() {
                assert!(Object::decode(&encoded[..size], DecodeLimits::default()).is_err());
            }
            let mut extra = encoded;
            extra.push(0);
            assert!(Object::decode(&extra, DecodeLimits::default()).is_err());
        }
    }
}
