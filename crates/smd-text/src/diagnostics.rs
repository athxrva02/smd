//! Thread-local logical allocation/work events, not global allocator hooks.
//!
//! Counters cover instrumented primitives on the current thread. They exclude
//! allocator headers, temporary Vec growth and uninstrumented caller work. A
//! measurement is a delta of monotonic counters; nested measurements are safe.
use std::cell::Cell;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkStats {
    pub node_allocations: u64,
    pub entry_allocations: u64,
    pub chunk_allocations: u64,
    pub source_allocations: u64,
    pub bytes_copied: u64,
    pub hashes_computed: u64,
    /// Payload bytes only; excludes the fixed object-envelope header.
    pub bytes_hashed: u64,
    pub materialized_bytes: u64,
}
thread_local! { static COUNTERS: Cell<WorkStats> = const { Cell::new(WorkStats { node_allocations:0,entry_allocations:0, chunk_allocations:0, source_allocations:0,bytes_copied:0,hashes_computed:0,bytes_hashed:0,materialized_bytes:0 }) }; }
pub fn snapshot() -> WorkStats {
    COUNTERS.with(Cell::get)
}
pub fn measure<T>(operation: impl FnOnce() -> T) -> (T, WorkStats) {
    let before = snapshot();
    let result = operation();
    let after = snapshot();
    (
        result,
        WorkStats {
            entry_allocations: after
                .entry_allocations
                .saturating_sub(before.entry_allocations),
            node_allocations: after
                .node_allocations
                .saturating_sub(before.node_allocations),
            chunk_allocations: after
                .chunk_allocations
                .saturating_sub(before.chunk_allocations),
            source_allocations: after
                .source_allocations
                .saturating_sub(before.source_allocations),
            bytes_copied: after.bytes_copied.saturating_sub(before.bytes_copied),
            hashes_computed: after.hashes_computed.saturating_sub(before.hashes_computed),
            bytes_hashed: after.bytes_hashed.saturating_sub(before.bytes_hashed),
            materialized_bytes: after
                .materialized_bytes
                .saturating_sub(before.materialized_bytes),
        },
    )
}
fn update(f: impl FnOnce(&mut WorkStats)) {
    COUNTERS.with(|cell| {
        let mut value = cell.get();
        f(&mut value);
        cell.set(value);
    });
}
pub(crate) fn entry_allocated() {
    update(|s| s.entry_allocations = s.entry_allocations.saturating_add(1));
}
pub(crate) fn node_allocated() {
    update(|s| s.node_allocations = s.node_allocations.saturating_add(1));
}
pub(crate) fn chunk_allocated() {
    update(|s| s.chunk_allocations = s.chunk_allocations.saturating_add(1));
}
pub(crate) fn source_allocated(bytes: usize) {
    update(|s| {
        s.source_allocations = s.source_allocations.saturating_add(1);
        s.bytes_copied = s.bytes_copied.saturating_add(bytes as u64);
    });
}
pub(crate) fn copied(bytes: usize) {
    update(|s| s.bytes_copied = s.bytes_copied.saturating_add(bytes as u64));
}
pub(crate) fn materialized(bytes: usize) {
    update(|s| s.materialized_bytes = s.materialized_bytes.saturating_add(bytes as u64));
}
pub(crate) fn hashed_payload(bytes: usize) {
    update(|s| {
        s.hashes_computed = s.hashes_computed.saturating_add(1);
        s.bytes_hashed = s.bytes_hashed.saturating_add(bytes as u64);
    });
}
