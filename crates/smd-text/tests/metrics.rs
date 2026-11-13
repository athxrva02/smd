use smd_text::{SourceBuffer, Splice, TEXT_CHUNK_BYTES, TextError, diagnostics};

#[test]
fn local_edit_does_not_copy_or_hash_the_retained_document() {
    let text = "x".repeat(4 * 1024 * 1024);
    let (source, initial) = diagnostics::measure(|| SourceBuffer::from(text.as_str()));
    assert_eq!(initial.bytes_copied, text.len() as u64);
    assert_eq!(initial.chunk_allocations, 256);
    assert_eq!(source.piece_count(), 256);
    let root = source.root_hash();
    let (changed, work) = diagnostics::measure(|| {
        source
            .apply(&[Splice {
                range: 100..101,
                insert: "z".into(),
            }])
            .unwrap()
    });
    assert_eq!(work.bytes_copied, 1);
    assert_eq!(
        work.hashes_computed,
        work.node_allocations + work.chunk_allocations
    );
    assert!(work.bytes_hashed > 0);
    assert!(work.bytes_hashed < 64 * 1024, "{work:?}");
    assert!(work.node_allocations < 128, "{work:?}");
    assert_eq!(work.chunk_allocations, 1);
    assert_ne!(root, changed.root_hash());
    assert_eq!(source.root_hash(), root);
    assert_eq!(source.read(99..102).unwrap(), "xxx");
    assert_eq!(changed.read(99..102).unwrap(), "xzx");
    let (_, reads) = diagnostics::measure(|| {
        source.root_hash();
        source.read(0..3).unwrap();
    });
    assert_eq!(reads.hashes_computed, 0);
    assert_eq!(reads.bytes_copied, 0);
}

#[test]
fn bounded_materialization_rejects_before_copying() {
    let source = SourceBuffer::from("α\r\nβ");
    let (result, work) = diagnostics::measure(|| source.try_to_source(source.len() - 1));
    assert_eq!(result, Err(TextError::MaterializationLimit));
    assert_eq!(work.bytes_copied, 0);
    assert_eq!(work.materialized_bytes, 0);
    let (result, work) = diagnostics::measure(|| source.try_to_source(source.len()).unwrap());
    assert_eq!(result, "α\r\nβ");
    assert_eq!(work.bytes_copied, source.len() as u64);
    assert_eq!(work.materialized_bytes, source.len() as u64);
}

#[test]
fn chunk_boundaries_preserve_utf8_and_crlf() {
    for suffix in ["é\r\nβ", "\r\nβ", "🦀\n"] {
        let text = format!("{}{suffix}", "x".repeat(TEXT_CHUNK_BYTES - 1));
        let source = SourceBuffer::from(text.as_str());
        assert_eq!(source.to_source(), text);
        assert_eq!(source.piece_count(), 2);
        for offset in (TEXT_CHUNK_BYTES - 4..=text.len()).chain([0]) {
            if let Ok(expected) = smd_types::LineColumn::at(&text, offset) {
                assert_eq!(source.line_column(offset).unwrap(), expected);
            } else {
                assert!(source.line_column(offset).is_err());
            }
        }
    }
}

#[test]
fn nested_and_thread_local_measurements_do_not_reset_counters() {
    let ((source, inner), outer) =
        diagnostics::measure(|| diagnostics::measure(|| SourceBuffer::from("abc")));
    assert_eq!(source.len(), 3);
    assert_eq!(outer, inner);
    let fresh = std::thread::spawn(diagnostics::snapshot).join().unwrap();
    assert_eq!(fresh, diagnostics::WorkStats::default());
}
