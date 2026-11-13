use proptest::prelude::*;
use smd_text::positions::{Gravity, SpanId, SpanIndex, TrackedSpan};

fn span(id: u64, start: usize, end: usize) -> TrackedSpan {
    TrackedSpan {
        id: SpanId(id),
        range: start..end,
        start_gravity: Gravity::Right,
        end_gravity: Gravity::Left,
    }
}

fn assert_lookup(index: &SpanIndex) {
    for expected in index.spans() {
        assert_eq!(index.get(expected.id), Some(expected));
    }
    assert_eq!(index.get(SpanId(u64::MAX)), None);
}

#[test]
fn identity_lookup_and_removal_follow_lazy_positions_across_snapshots() {
    let mut original = SpanIndex::new();
    for id in 0..4096 {
        original = original
            .insert(span(id, id as usize * 4 + 2, id as usize * 4 + 3))
            .unwrap();
    }
    let shifted = original.apply_edit(0..0, 100).unwrap().index;
    assert!(shifted.routing_visits() < 200);
    assert_lookup(&original);
    assert_lookup(&shifted);
    let removed = shifted.remove_id(SpanId(2048)).unwrap();
    assert_eq!(removed.get(SpanId(2048)), None);
    assert_eq!(original.get(SpanId(2048)).unwrap().range, 8194..8195);
    assert_eq!(shifted.get(SpanId(2048)).unwrap().range, 8294..8295);
    let replaced = shifted.apply_edit(8294..8295, 2).unwrap();
    assert_eq!(replaced.index.get(SpanId(2048)), None);
    assert_lookup(&replaced.index);
    assert_lookup(&removed);
}

proptest! {
    #[test]
    fn lookup_matches_enumeration_after_mixed_lazy_edits(
        operations in prop::collection::vec((any::<usize>(), any::<usize>(), 0usize..12, any::<bool>()), 0..64)
    ) {
        let mut index = SpanIndex::new();
        for id in 0..64 { index = index.insert(span(id, id as usize * 5, id as usize * 5 + 2)).unwrap(); }
        for (a,b,inserted,removing) in operations {
            let old = index.clone();
            if removing && !index.is_empty() {
                let items=index.spans();
                index = index.remove_id(items[a % items.len()].id).unwrap();
            } else {
                let a=a%400; let b=b%400;
                index = index.apply_edit(a.min(b)..a.max(b),inserted).unwrap().index;
            }
            assert_lookup(&index);
            assert_lookup(&old);
        }
    }
}
