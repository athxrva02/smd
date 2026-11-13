//! Position transforms checked against a flat, absolute-offset oracle.
use proptest::prelude::*;
use smd_text::positions::{Gravity, PositionError, SpanId, SpanIndex, TrackedSpan};
use std::ops::Range;

fn span(id: u64, range: Range<usize>, start_gravity: Gravity, end_gravity: Gravity) -> TrackedSpan {
    TrackedSpan {
        id: SpanId(id),
        range,
        start_gravity,
        end_gravity,
    }
}
fn sorted(mut spans: Vec<TrackedSpan>) -> Vec<TrackedSpan> {
    spans.sort_by_key(|span| (span.range.start, span.id.0));
    spans
}
fn point(offset: usize, gravity: Gravity, edit: &Range<usize>, inserted: usize) -> usize {
    if offset < edit.start {
        offset
    } else if offset > edit.end {
        if inserted >= edit.len() {
            offset + (inserted - edit.len())
        } else {
            offset - (edit.len() - inserted)
        }
    } else {
        match gravity {
            Gravity::Left => edit.start,
            Gravity::Right => edit.start + inserted,
        }
    }
}
fn oracle_edit(
    spans: &[TrackedSpan],
    edit: Range<usize>,
    inserted: usize,
) -> (Vec<TrackedSpan>, Vec<TrackedSpan>) {
    if edit.is_empty() && inserted == 0 {
        return (spans.to_vec(), Vec::new());
    }
    let mut retained = Vec::new();
    let mut invalidated = Vec::new();
    for span in spans {
        let overlaps = if edit.is_empty() {
            span.range.start < edit.start && span.range.end > edit.start
        } else if span.range.is_empty() {
            edit.start < span.range.start && span.range.start < edit.end
        } else {
            span.range.start < edit.end && span.range.end > edit.start
        };
        if overlaps {
            invalidated.push(span.clone());
            continue;
        }
        let start = point(span.range.start, span.start_gravity, &edit, inserted);
        let end = point(span.range.end, span.end_gravity, &edit, inserted);
        if start > end {
            invalidated.push(span.clone());
            continue;
        }
        let mut changed = span.clone();
        changed.range = start..end;
        retained.push(changed);
    }
    (sorted(retained), sorted(invalidated))
}
fn oracle_overlaps(spans: &[TrackedSpan], range: Range<usize>) -> Vec<TrackedSpan> {
    spans
        .iter()
        .filter(|span| {
            if range.is_empty() {
                (span.range.start < range.start && range.start < span.range.end)
                    || (span.range.is_empty() && span.range.start == range.start)
            } else if span.range.is_empty() {
                range.start <= span.range.start && span.range.start < range.end
            } else {
                span.range.start < range.end && span.range.end > range.start
            }
        })
        .cloned()
        .collect()
}
fn index(spans: &[TrackedSpan]) -> SpanIndex {
    spans.iter().fold(SpanIndex::new(), |index, span| {
        index.insert(span.clone()).unwrap()
    })
}

#[test]
fn insertion_gravity_distinguishes_touching_crossing_and_point_spans() {
    use Gravity::{Left as L, Right as R};
    let spans = vec![
        span(1, 0..5, L, L),
        span(2, 0..5, L, R),
        span(3, 4..8, L, R),
        span(4, 5..10, L, R),
        span(5, 5..10, R, R),
        span(6, 5..5, L, R),
        span(7, 5..5, R, L),
        span(8, 5..5, L, L),
        span(9, 5..5, R, R),
        span(10, 8..12, L, R),
    ];
    let original = index(&spans);
    let expected = oracle_edit(&sorted(spans.clone()), 5..5, 3);
    let result = original.apply_edit(5..5, 3).unwrap();
    assert_eq!(result.index.spans(), expected.0);
    assert_eq!(sorted(result.invalidated), expected.1);
    assert_eq!(original.spans(), sorted(spans));
    assert_eq!(
        expected.1.iter().map(|s| s.id.0).collect::<Vec<_>>(),
        vec![3, 7]
    );
}

#[test]
fn replacement_boundaries_and_nested_ranges_follow_flat_oracle() {
    use Gravity::{Left as L, Right as R};
    let spans = vec![
        span(1, 0..30, L, R),
        span(2, 5..10, L, R),
        span(3, 10..20, L, R),
        span(4, 20..25, L, R),
        span(5, 20..25, R, R),
        span(6, 10..10, R, R),
        span(7, 20..20, L, L),
        span(8, 15..15, L, R),
        span(9, 12..18, L, R),
    ];
    let original = index(&spans);
    let expected = oracle_edit(&sorted(spans.clone()), 10..20, 4);
    let result = original.apply_edit(10..20, 4).unwrap();
    assert_eq!(result.index.spans(), expected.0);
    assert_eq!(sorted(result.invalidated), expected.1);
    assert_eq!(original.spans(), sorted(spans));
}

#[test]
fn overlap_queries_handle_nested_ranges_points_and_half_open_edges() {
    use Gravity::{Left as L, Right as R};
    let spans = sorted(vec![
        span(1, 0..100, L, R),
        span(2, 10..20, L, R),
        span(3, 20..30, L, R),
        span(4, 20..20, L, R),
        span(5, 0..0, L, L),
        span(6, 100..100, R, R),
    ]);
    let index = index(&spans);
    for range in [0..0, 20..20, 100..100, 10..20, 20..21, 0..100, 100..101] {
        assert_eq!(
            index.overlaps(range.clone()).unwrap(),
            oracle_overlaps(&spans, range)
        );
    }
    assert!(matches!(
        index.overlaps(Range { start: 5, end: 4 }),
        Err(PositionError::InvalidRange)
    ));
}

#[test]
fn global_ids_missing_keys_and_invalid_edits_fail_atomically() {
    use Gravity::{Left as L, Right as R};
    let original = index(&[span(1, 5..10, L, R), span(2, 15..20, L, R)]);
    let expected = original.spans();
    assert!(matches!(
        original.insert(span(1, 99..100, L, R)),
        Err(PositionError::DuplicateId)
    ));
    assert!(matches!(
        original.insert(span(3, Range { start: 10, end: 9 }, L, R)),
        Err(PositionError::InvalidRange)
    ));
    assert!(matches!(
        original.remove(6, SpanId(1)),
        Err(PositionError::MissingSpan)
    ));
    assert!(matches!(
        original.remove(5, SpanId(99)),
        Err(PositionError::MissingSpan)
    ));
    assert!(matches!(
        original.apply_edit(Range { start: 10, end: 9 }, 1),
        Err(PositionError::InvalidRange)
    ));
    assert!(matches!(
        original.apply_edit(1..1, usize::MAX),
        Err(PositionError::Overflow)
    ));
    assert_eq!(original.spans(), expected);
    let removed = original.remove(5, SpanId(1)).unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed.insert(span(1, 100..101, L, R)).unwrap().len(), 2);
    let invalidated = original.apply_edit(6..7, 0).unwrap();
    assert_eq!(invalidated.invalidated.len(), 1);
    assert!(invalidated.index.insert(span(1, 100..101, L, R)).is_ok());
    assert_eq!(original.spans(), expected);
}

#[test]
fn lazy_positive_and_negative_suffix_shifts_preserve_snapshots_and_keyed_removal() {
    use Gravity::{Left as L, Right as R};
    let spans: Vec<_> = (0..4096)
        .map(|n| span(n, 100 + n as usize * 4..102 + n as usize * 4, L, R))
        .collect();
    let original = index(&spans);
    let mut current = original.clone();
    let mut expected = spans.clone();
    for (edit, inserted) in [(0..0, 50), (2..22, 0), (0..1, 7), (0..0, 100)] {
        expected = oracle_edit(&expected, edit.clone(), inserted).0;
        current = current.apply_edit(edit, inserted).unwrap().index;
        assert_eq!(current.spans(), expected);
    }
    assert_eq!(original.spans(), spans);
    let target = &expected[2048];
    let removed = current.remove(target.range.start, target.id).unwrap();
    assert_eq!(removed.len(), expected.len() - 1);
    assert_eq!(current.len(), expected.len());
    assert!(removed.spans().iter().all(|span| span.id != target.id));
}

#[test]
fn overflow_in_far_suffix_is_reported_without_changing_retained_index() {
    use Gravity::{Left as L, Right as R};
    let original = index(&[
        span(1, 5..8, L, R),
        span(2, usize::MAX - 1..usize::MAX, L, R),
    ]);
    let expected = original.spans();
    assert!(matches!(
        original.apply_edit(0..0, 1),
        Err(PositionError::Overflow)
    ));
    assert_eq!(original.spans(), expected);
    let shifted = original.apply_edit(0..1, 0).unwrap();
    assert_eq!(shifted.index.spans()[1].range.end, usize::MAX - 1);
}

#[test]
fn empty_edits_preserve_spans_crossing_the_edit_position() {
    use Gravity::{Left as L, Right as R};
    let original = index(&[span(1, 0..10, L, R), span(2, 5..5, R, L)]);
    let result = original.apply_edit(5..5, 0).unwrap();
    assert!(result.invalidated.is_empty());
    assert_eq!(result.index.spans(), original.spans());
    let empty = SpanIndex::default();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(
        empty
            .apply_edit(usize::MAX..usize::MAX, 0)
            .unwrap()
            .index
            .is_empty()
    );
}

proptest! {
    #[test]
    fn random_edit_and_query_traces_match_absolute_offset_oracle(
        raw in prop::collection::vec((0..150usize, 0..150usize, any::<bool>(), any::<bool>()), 0..80),
        edits in prop::collection::vec((0..200usize, 0..200usize, 0..20usize), 0..40),
    ) {
        let mut expected = sorted(raw.into_iter().enumerate().map(|(id, (a,b,left,right))| span(id as u64, a.min(b)..a.max(b), if left { Gravity::Left } else { Gravity::Right }, if right { Gravity::Right } else { Gravity::Left })).collect());
        let mut current = index(&expected);
        for (a,b,inserted) in edits {
            let edit = a.min(b)..a.max(b);
            let old = current.clone();
            let old_spans = expected.clone();
            prop_assert_eq!(current.overlaps(edit.clone()).unwrap(), oracle_overlaps(&expected, edit.clone()));
            let (retained, invalidated) = oracle_edit(&expected, edit.clone(), inserted);
            let result = current.apply_edit(edit, inserted).unwrap();
            prop_assert_eq!(sorted(result.invalidated), invalidated);
            current = result.index;
            expected = retained;
            prop_assert_eq!(current.spans(), expected.clone());
            prop_assert_eq!(current.len(), expected.len());
            prop_assert_eq!(current.is_empty(), expected.is_empty());
            prop_assert_eq!(old.spans(), old_spans);
            for point in [0, a, b, 200] {
                prop_assert_eq!(current.overlaps(point..point).unwrap(), oracle_overlaps(&expected, point..point));
            }
        }
    }

    #[test]
    fn interleaved_insert_remove_and_edit_trace_preserves_membership(
        operations in prop::collection::vec((0..4u8, 0..200usize, 0..200usize, 0..20usize), 0..100),
    ) {
        let mut current = SpanIndex::new();
        let mut expected = Vec::<TrackedSpan>::new();
        for (step, (operation, a, b, inserted)) in operations.into_iter().enumerate() {
            let before = current.clone();
            let old = expected.clone();
            match operation {
                0 => {
                    let new_span = span(step as u64, a.min(b)..a.max(b), if step % 2 == 0 { Gravity::Left } else { Gravity::Right }, if step % 3 == 0 { Gravity::Left } else { Gravity::Right });
                    current = current.insert(new_span.clone()).unwrap();
                    expected.push(new_span);
                    expected = sorted(expected);
                }
                1 if !expected.is_empty() => {
                    let removed = expected.remove(a % expected.len());
                    current = current.remove(removed.range.start, removed.id).unwrap();
                    prop_assert!(matches!(current.remove(removed.range.start, removed.id), Err(PositionError::MissingSpan)));
                }
                2 => {
                    let (retained, invalidated) = oracle_edit(&expected, a.min(b)..a.max(b), inserted);
                    let result = current.apply_edit(a.min(b)..a.max(b), inserted).unwrap();
                    prop_assert_eq!(sorted(result.invalidated), invalidated);
                    current = result.index;
                    expected = retained;
                }
                _ => prop_assert_eq!(current.overlaps(a.min(b)..a.max(b)).unwrap(), oracle_overlaps(&expected, a.min(b)..a.max(b))),
            }
            prop_assert_eq!(current.spans(), expected.clone());
            prop_assert_eq!(current.len(), expected.len());
            prop_assert_eq!(before.spans(), old);
        }
    }

}
