//! Black-box regression tests for the exact-source snapshot contract.
use proptest::prelude::*;
use smd_text::{SourceBuffer, Splice, TextError};
use std::ops::Range;

fn boundaries(source: &str) -> Vec<usize> {
    source
        .char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(source.len()))
        .filter(|&offset| {
            !(offset > 0
                && source.as_bytes()[offset - 1] == b'\r'
                && source.as_bytes().get(offset) == Some(&b'\n'))
        })
        .collect()
}

#[test]
fn unsorted_adjacent_splices_use_original_coordinates() {
    let original = SourceBuffer::from("αbcdef\r\nend");
    let result = original
        .apply(&[
            Splice {
                range: 7..9,
                insert: "\n".into(),
            },
            Splice {
                range: 4..6,
                insert: "XYZ".into(),
            },
            Splice {
                range: 2..4,
                insert: "β".into(),
            },
            Splice {
                range: 9..9,
                insert: "!".into(),
            },
        ])
        .unwrap();
    assert_eq!(result.to_source(), "αβXYZf\n!end");
    assert_eq!(original.to_source(), "αbcdef\r\nend");
    assert_eq!(result.read(2..7).unwrap(), "βXYZ");
}

#[test]
fn crlf_created_between_pieces_is_an_indivisible_boundary() {
    let original = SourceBuffer::from("a\rb");
    let result = original
        .apply(&[Splice {
            range: 2..2,
            insert: "\n".into(),
        }])
        .unwrap();
    assert_eq!(result.to_source(), "a\r\nb");
    for range in [2..2, 1..2, 2..3] {
        assert_eq!(result.read(range.clone()), Err(TextError::InvalidRange));
        assert_eq!(
            result
                .apply(&[Splice {
                    range,
                    insert: "x".into(),
                }])
                .unwrap_err(),
            TextError::InvalidRange
        );
    }
    assert_eq!(result.read(1..3).unwrap(), "\r\n");
    assert_eq!(original.read(2..3).unwrap(), "b");

    // Deletion can create CRLF across two existing source slices as well.
    let joined = SourceBuffer::from("\rX\n")
        .apply(&[Splice {
            range: 1..2,
            insert: String::new(),
        }])
        .unwrap();
    assert_eq!(joined.to_source(), "\r\n");
    assert_eq!(joined.validate_range(&(1..1)), Err(TextError::InvalidRange));
    assert_eq!(joined.read(0..2).unwrap(), "\r\n");
}

#[test]
fn fragmented_edits_keep_old_snapshots_and_selected_reads_exact() {
    let mut buffer = SourceBuffer::from("α\r\nω");
    let mut flat = buffer.to_source();
    let mut snapshots = Vec::new();
    for index in 0..1024 {
        // Alternating ends exercises joins with highly asymmetric inputs.
        let at = if index % 2 == 0 { 0 } else { flat.len() };
        let inserted = format!("[{index}]é");
        if index % 128 == 0 {
            snapshots.push((buffer.clone(), flat.clone()));
        }
        buffer = buffer
            .apply(&[Splice {
                range: at..at,
                insert: inserted.clone(),
            }])
            .unwrap();
        flat.insert_str(at, &inserted);
        assert_eq!(buffer.len(), flat.len());
        assert_eq!(buffer.read(at..at + inserted.len()).unwrap(), inserted);
    }
    assert_eq!(buffer.to_source(), flat);
    for (snapshot, expected) in snapshots {
        assert_eq!(snapshot.to_source(), expected);
    }
    let empty = buffer
        .apply(&[Splice {
            range: 0..buffer.len(),
            insert: String::new(),
        }])
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.piece_count(), 0);
    assert_eq!(empty.read(0..0).unwrap(), "");
    assert_eq!(buffer.to_source(), flat);
}

#[test]
fn interior_fragmentation_and_bulk_deletion_preserve_exact_bytes() {
    let mut buffer = SourceBuffer::from("seed");
    let mut flat = String::from("seed");
    for index in 0..768usize {
        let at = (index * 7919) % (flat.len() + 1);
        let text = ((b'a' + (index % 26) as u8) as char).to_string();
        buffer = buffer
            .apply(&[Splice {
                range: at..at,
                insert: text.clone(),
            }])
            .unwrap();
        flat.insert_str(at, &text);
    }
    let original = buffer.clone();
    let original_flat = flat.clone();
    for step in 0..8 {
        let width = 1 + step;
        let edits: Vec<_> = (0..flat.len())
            .step_by(width * 3)
            .map(|start| Splice {
                range: start..(start + width).min(flat.len()),
                insert: String::new(),
            })
            .collect();
        buffer = buffer.apply(&edits).unwrap();
        for edit in edits.iter().rev() {
            flat.replace_range(edit.range.clone(), "");
        }
        assert_eq!(buffer.to_source(), flat);
        assert_eq!(buffer.len(), flat.len());
        assert_eq!(original.to_source(), original_flat);
    }
}

proptest! {
    #[test]
    fn simultaneous_batches_match_flat_reference(
        chars in prop::collection::vec(any::<char>(), 0..128),
        batches in prop::collection::vec(
            prop::collection::vec((any::<usize>(), prop::collection::vec(any::<char>(), 0..8)), 0..12),
            0..24,
        ),
    ) {
        let mut flat: String = chars.into_iter().collect();
        let mut buffer = SourceBuffer::from(flat.as_str());
        for batch in batches {
            let points = boundaries(&flat);
            let mut endpoints: Vec<_> = batch.iter().map(|(index, _)| points[index % points.len()]).collect();
            endpoints.sort_unstable();
            endpoints.dedup();
            let ranges: Vec<Range<usize>> = endpoints.chunks_exact(2).map(|pair| pair[0]..pair[1]).collect();
            let mut edits: Vec<_> = ranges.into_iter().zip(batch.iter()).map(|(range, (_, chars))| Splice {
                range,
                insert: chars.iter().collect(),
            }).collect();
            let previous = buffer.clone();
            let previous_flat = flat.clone();
            // The public API accepts unsorted original-coordinate batches.
            edits.reverse();
            buffer = buffer.apply(&edits).unwrap();
            for edit in &edits {
                flat.replace_range(edit.range.clone(), &edit.insert);
            }
            prop_assert_eq!(buffer.to_source(), flat.clone());
            prop_assert_eq!(previous.to_source(), previous_flat);
            prop_assert_eq!(buffer.len(), flat.len());
            for pair in boundaries(&flat).windows(2) {
                let actual = buffer.read(pair[0]..pair[1]).unwrap();
                prop_assert_eq!(actual.as_ref(), &flat[pair[0]..pair[1]]);
            }
        }
    }
}
