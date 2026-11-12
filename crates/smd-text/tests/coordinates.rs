//! Public coordinate behavior checked against the independent flat-source oracle.
use proptest::prelude::*;
use smd_text::{SourceBuffer, Splice};
use smd_types::LineColumn;

fn boundaries(source: &str) -> Vec<usize> {
    (0..=source.len())
        .filter(|&offset| LineColumn::at(source, offset).is_ok())
        .collect()
}

fn assert_coordinates(buffer: &SourceBuffer, flat: &str) {
    assert_eq!(buffer.len(), flat.len());
    assert_eq!(
        buffer.line_count(),
        LineColumn::at(flat, flat.len()).unwrap().line
    );
    for offset in 0..=flat.len() {
        match LineColumn::at(flat, offset) {
            Ok(expected) => {
                assert_eq!(
                    buffer.line_column(offset).unwrap(),
                    expected,
                    "offset {offset} in {flat:?}"
                );
                assert_eq!(
                    buffer.byte_offset(expected).unwrap(),
                    offset,
                    "position {expected:?} in {flat:?}"
                );
            }
            Err(_) => assert!(
                buffer.line_column(offset).is_err(),
                "offset {offset} in {flat:?}"
            ),
        }
    }
}

#[test]
fn mixed_line_endings_unicode_and_trailing_empty_line_match_reference() {
    for source in [
        "",
        "é",
        "é\r\na\rb\nc",
        "\r",
        "\n",
        "\r\n",
        "\r\r\n\n",
        "α\r\nβ\n",
    ] {
        let buffer = SourceBuffer::from(source);
        assert_coordinates(&buffer, source);
    }
    let buffer = SourceBuffer::from("é\r\na\rb\nc");
    assert_eq!(buffer.line_count(), 4);
    assert_eq!(
        buffer
            .byte_offset(LineColumn { line: 1, column: 2 })
            .unwrap(),
        2
    );
    assert_eq!(
        buffer
            .byte_offset(LineColumn { line: 2, column: 0 })
            .unwrap(),
        4
    );
    assert_eq!(
        buffer
            .byte_offset(LineColumn { line: 4, column: 1 })
            .unwrap(),
        buffer.len()
    );
}

#[test]
fn positions_reject_invalid_lines_columns_and_utf8_or_separator_interiors() {
    let buffer = SourceBuffer::from("é\r\nz\n");
    for position in [
        LineColumn { line: 0, column: 0 },
        LineColumn { line: 4, column: 0 },
        LineColumn { line: 1, column: 1 }, // UTF-8 interior.
        LineColumn { line: 1, column: 3 }, // Between CR and LF.
        LineColumn { line: 1, column: 4 }, // Next line is not a column of line one.
        LineColumn { line: 2, column: 2 },
        LineColumn { line: 3, column: 1 },
        LineColumn {
            line: usize::MAX,
            column: 0,
        },
        LineColumn {
            line: 1,
            column: usize::MAX,
        },
    ] {
        assert!(
            buffer.byte_offset(position).is_err(),
            "accepted {position:?}"
        );
    }
    assert!(buffer.line_column(buffer.len() + 1).is_err());
    assert!(buffer.line_column(usize::MAX).is_err());
    let empty = SourceBuffer::from("");
    assert_eq!(
        empty
            .byte_offset(LineColumn { line: 1, column: 0 })
            .unwrap(),
        0
    );
    assert!(
        empty
            .byte_offset(LineColumn { line: 1, column: 1 })
            .is_err()
    );
}

#[test]
fn cross_piece_crlf_is_one_separator_and_snapshots_keep_original_coordinates() {
    let original = SourceBuffer::from("α\rX\nβ");
    let joined = original
        .apply(&[Splice {
            range: 3..4,
            insert: String::new(),
        }])
        .unwrap();
    assert_coordinates(&original, "α\rX\nβ");
    assert_coordinates(&joined, "α\r\nβ");
    assert_eq!(original.line_count(), 3);
    assert_eq!(joined.line_count(), 2);

    let before = SourceBuffer::from("α\rβ");
    let inserted = before
        .apply(&[Splice {
            range: 3..3,
            insert: "\n".into(),
        }])
        .unwrap();
    assert_coordinates(&before, "α\rβ");
    assert_coordinates(&inserted, "α\r\nβ");
    // A CR inserted before an existing LF also joins two independently indexed chunks.
    let before = SourceBuffer::from("α\nβ");
    let inserted = before
        .apply(&[Splice {
            range: 2..2,
            insert: "\r".into(),
        }])
        .unwrap();
    assert_coordinates(&inserted, "α\r\nβ");

    let multiple = SourceBuffer::from("\rX\n\rY\n")
        .apply(&[
            Splice {
                range: 4..5,
                insert: String::new(),
            },
            Splice {
                range: 1..2,
                insert: String::new(),
            },
        ])
        .unwrap();
    assert_coordinates(&multiple, "\r\n\r\n");
}

#[test]
fn fragmented_many_line_tree_resolves_each_offset_and_inverse() {
    let mut buffer = SourceBuffer::from("");
    let mut flat = String::new();
    for index in 0..257 {
        let text = match index % 4 {
            0 => "é\r",
            1 => "\nβ",
            2 => "\r\n",
            _ => "x\n",
        };
        let at = if index % 2 == 0 { 0 } else { flat.len() };
        buffer = buffer
            .apply(&[Splice {
                range: at..at,
                insert: text.into(),
            }])
            .unwrap();
        flat.insert_str(at, text);
    }
    assert_coordinates(&buffer, &flat);
}

#[test]
fn every_short_separator_sequence_agrees_across_fragmentation_shapes() {
    let alphabet = ["a", "\r", "\n"];
    for length in 0..=6_u32 {
        for mut code in 0..3_usize.pow(length) {
            let mut flat = String::new();
            for _ in 0..length {
                flat.push_str(alphabet[code % 3]);
                code /= 3;
            }
            let mut appended = SourceBuffer::from("");
            for character in flat.chars() {
                let at = appended.len();
                appended = appended
                    .apply(&[Splice {
                        range: at..at,
                        insert: character.to_string(),
                    }])
                    .unwrap();
            }
            let mut prepended = SourceBuffer::from("");
            for character in flat.chars().rev() {
                prepended = prepended
                    .apply(&[Splice {
                        range: 0..0,
                        insert: character.to_string(),
                    }])
                    .unwrap();
            }
            assert_coordinates(&appended, &flat);
            assert_coordinates(&prepended, &flat);
            assert_coordinates(&SourceBuffer::from(flat.as_str()), &flat);
        }
    }
}

proptest! {
    #[test]
    fn edited_coordinates_match_flat_reference(
        chars in prop::collection::vec(prop_oneof![Just('\r'), Just('\n'), any::<char>()], 0..48),
        edits in prop::collection::vec(
            (any::<usize>(), any::<usize>(), prop::collection::vec(prop_oneof![Just('\r'), Just('\n'), any::<char>()], 0..8)),
            0..24,
        ),
    ) {
        let mut flat: String = chars.into_iter().collect();
        let mut buffer = SourceBuffer::from(flat.as_str());
        assert_coordinates(&buffer, &flat);
        for (a, b, replacement) in edits {
            let points = boundaries(&flat);
            let a = points[a % points.len()];
            let b = points[b % points.len()];
            let range = a.min(b)..a.max(b);
            let replacement: String = replacement.into_iter().collect();
            let previous = buffer.clone();
            let old_flat = flat.clone();
            buffer = buffer.apply(&[Splice { range: range.clone(), insert: replacement.clone() }]).unwrap();
            flat.replace_range(range, &replacement);
            assert_coordinates(&buffer, &flat);
            assert_coordinates(&previous, &old_flat);
        }
    }
}
