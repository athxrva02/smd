use smd_text::{RetentionStats, SourceBuffer, Splice};
use std::{mem::size_of, sync::Arc};

#[test]
fn snapshot_union_deduplicates_shared_nodes_indexes_and_source() {
    let original = SourceBuffer::from("a\r\nb\n");
    let original_stats = SourceBuffer::retained_stats(&[&original]);
    assert_eq!(original_stats.nodes, 1);
    assert_eq!(original_stats.leaf_nodes, 1);
    assert_eq!(original_stats.source_bytes, original.len());
    assert_eq!(original_stats.line_index_bytes, 2 * size_of::<usize>());
    let changed = original
        .apply(&[Splice {
            range: 0..0,
            insert: "x".into(),
        }])
        .unwrap();
    let stats = SourceBuffer::retained_stats(&[&original, &changed, &changed]);
    assert_eq!(stats.nodes, 3);
    assert_eq!(stats.leaf_nodes, 2);
    assert_eq!(stats.max_height, 2);
    assert_eq!(stats.indexed_chunks, 2);
    assert_eq!(stats.source_allocations, 2);
    assert_eq!(stats.source_bytes, original.len() + 1);
    assert_eq!(stats.line_index_bytes, original_stats.line_index_bytes);
    assert_eq!(stats, SourceBuffer::retained_stats(&[&changed]));
}

#[test]
fn independently_indexed_shared_input_counts_source_once() {
    let allocation: Arc<str> = Arc::from("a\r\nb\n");
    let first = SourceBuffer::new(allocation.clone());
    let second = SourceBuffer::new(allocation.clone());
    let stats = SourceBuffer::retained_stats(&[&first, &second]);
    assert_eq!(stats.nodes, 2);
    assert_eq!(stats.indexed_chunks, 2);
    assert_eq!(stats.source_allocations, 1);
    assert_eq!(stats.source_bytes, allocation.len());
    assert_eq!(stats.line_index_bytes, 4 * size_of::<usize>());
}

#[test]
fn small_live_slices_report_entire_retained_backing_allocation() {
    let text = "large\n".repeat(1024);
    let original = SourceBuffer::from(text.as_str());
    let sliced = original
        .apply(&[Splice {
            range: 0..text.len() - 1,
            insert: String::new(),
        }])
        .unwrap();
    assert_eq!(sliced.len(), 1);
    let stats = SourceBuffer::retained_stats(&[&sliced]);
    assert_eq!(stats.source_bytes, text.len());
    assert_eq!(stats.line_index_bytes, 1024 * size_of::<usize>());
    let replaced = sliced
        .apply(&[Splice {
            range: 0..1,
            insert: "new".into(),
        }])
        .unwrap();
    let stats = SourceBuffer::retained_stats(&[&replaced]);
    assert_eq!(stats.source_bytes, 3);
    assert_eq!(stats.line_index_bytes, 0);
    assert_eq!(SourceBuffer::retained_stats(&[]), RetentionStats::default());
    assert_eq!(
        SourceBuffer::retained_stats(&[&SourceBuffer::from("")]),
        RetentionStats::default()
    );
}
