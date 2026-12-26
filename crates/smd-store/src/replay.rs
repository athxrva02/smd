//! Deterministic source and identity replay from an older validated checkpoint
//! through retained commit splices and identity deltas (STORAGE.md §6).

use crate::error::{StoreError, StoreResult};
use crate::types::{
    ByteRange, ByteSplice, DocumentCheckpointPayload, IdentityDelta, ReplayedBlock,
    ReplayedDocumentState,
};
use smd_text::SourceBuffer;
use smd_text::objects::ObjectId;
use smd_text::positions::{Gravity, SpanId, SpanIndex, TrackedSpan};
use smd_types::{BlockId, DocumentId, Sequence};
use std::collections::BTreeMap;

/// Replay a document's block identities and source spans from a verified
/// checkpoint through ordered `(commit_sequence, splices, identity_deltas)`
/// up to `target_sequence`, verifying every final live span against `final_source`.
pub(crate) fn replay_from_checkpoint(
    document_id: DocumentId,
    target_sequence: Sequence,
    final_source_root: ObjectId,
    final_source: SourceBuffer,
    checkpoint: &DocumentCheckpointPayload,
    steps: &[(Sequence, Vec<ByteSplice>, Vec<IdentityDelta>)],
) -> StoreResult<ReplayedDocumentState> {
    if checkpoint.document_id != document_id {
        return Err(StoreError::Corrupt(
            "checkpoint document_id does not match requested document".into(),
        ));
    }
    if checkpoint.sequence > target_sequence {
        return Err(StoreError::Corrupt(
            "checkpoint sequence exceeds target replay sequence".into(),
        ));
    }

    let mut span_index = SpanIndex::new();
    let mut next_span_id: u64 = 1;
    let mut block_to_span: BTreeMap<BlockId, SpanId> = BTreeMap::new();
    let mut blocks: BTreeMap<BlockId, ReplayedBlock> = BTreeMap::new();

    for entry in &checkpoint.blocks {
        if entry.live {
            if entry.start > entry.end {
                return Err(StoreError::Corrupt(format!(
                    "checkpoint block {} has inverted range {}..{}",
                    entry.block_id, entry.start, entry.end
                )));
            }
            let sid = SpanId(next_span_id);
            next_span_id += 1;
            span_index = span_index
                .insert(TrackedSpan {
                    id: sid,
                    range: entry.start..entry.end,
                    start_gravity: Gravity::Right,
                    end_gravity: Gravity::Left,
                })
                .map_err(|e| {
                    StoreError::Corrupt(format!(
                        "failed to index checkpoint block {}: {e}",
                        entry.block_id
                    ))
                })?;
            if block_to_span.insert(entry.block_id, sid).is_some() {
                return Err(StoreError::Corrupt(format!(
                    "duplicate block {} in checkpoint",
                    entry.block_id
                )));
            }
        }
        if blocks
            .insert(
                entry.block_id,
                ReplayedBlock {
                    block_id: entry.block_id,
                    kind: entry.kind.clone(),
                    range: entry.live.then_some(ByteRange {
                        start: entry.start,
                        end: entry.end,
                    }),
                    live: entry.live,
                    source_revision: entry.source_revision,
                    placement_revision: entry.placement_revision,
                    section_revision: entry.section_revision,
                },
            )
            .is_some()
        {
            return Err(StoreError::Corrupt(format!(
                "duplicate block metadata {} in checkpoint",
                entry.block_id
            )));
        }
    }

    for (seq, splices, deltas) in steps {
        if *seq <= checkpoint.sequence || *seq > target_sequence {
            return Err(StoreError::Corrupt(format!(
                "replay step sequence {seq} outside ({}, {target_sequence}]",
                checkpoint.sequence
            )));
        }

        // Validate simultaneous original-coordinate splices are non-overlapping,
        // then apply in descending start order so earlier edits don't shift later coordinates.
        let mut sorted: Vec<&ByteSplice> = splices.iter().collect();
        for s in &sorted {
            if s.start > s.end {
                return Err(StoreError::Corrupt(format!(
                    "commit {seq} contains inverted splice {}..{}",
                    s.start, s.end
                )));
            }
        }
        sorted.sort_by_key(|s| (s.start, s.end));
        for pair in sorted.windows(2) {
            if pair[0].end > pair[1].start
                || (pair[0].start == pair[1].start && pair[0].end == pair[1].end)
            {
                return Err(StoreError::Corrupt(format!(
                    "commit {seq} contains overlapping splices"
                )));
            }
        }
        for splice in sorted.into_iter().rev() {
            let edit = span_index
                .apply_edit(splice.start..splice.end, splice.insert.len())
                .map_err(|e| {
                    StoreError::Corrupt(format!(
                        "interval transformation failed at commit {seq}: {e}"
                    ))
                })?;
            span_index = edit.index;
        }

        // Apply identity deltas for this commit.
        for delta in deltas {
            if delta.document_id != document_id {
                continue;
            }
            if delta.live {
                let entry = blocks
                    .entry(delta.object_id)
                    .or_insert_with(|| ReplayedBlock {
                        block_id: delta.object_id,
                        kind: delta.kind.clone(),
                        range: delta.new_range,
                        live: true,
                        source_revision: delta.source_revision,
                        placement_revision: delta.placement_revision,
                        section_revision: delta.section_revision,
                    });
                entry.kind = delta.kind.clone();
                entry.live = true;
                entry.source_revision = delta.source_revision;
                entry.placement_revision = delta.placement_revision;
                entry.section_revision = delta.section_revision;

                if let Some(new_range) = delta.new_range {
                    if new_range.start > new_range.end {
                        return Err(StoreError::Corrupt(format!(
                            "delta at commit {seq} for {} has inverted range",
                            delta.object_id
                        )));
                    }
                    if let Some(old_sid) = block_to_span.get(&delta.object_id).copied()
                        && span_index.get(old_sid).is_some()
                    {
                        span_index = span_index.remove_id(old_sid).map_err(|e| {
                            StoreError::Corrupt(format!("failed removing old span: {e}"))
                        })?;
                    }
                    let sid = *block_to_span.entry(delta.object_id).or_insert_with(|| {
                        let id = SpanId(next_span_id);
                        next_span_id += 1;
                        id
                    });
                    span_index = span_index
                        .insert(TrackedSpan {
                            id: sid,
                            range: new_range.start..new_range.end,
                            start_gravity: Gravity::Right,
                            end_gravity: Gravity::Left,
                        })
                        .map_err(|e| {
                            StoreError::Corrupt(format!(
                                "failed inserting repaired span for {} at commit {seq}: {e}",
                                delta.object_id
                            ))
                        })?;
                } else {
                    // Unchanged or shifted live block must still have a valid span in SpanIndex.
                    let sid = block_to_span.get(&delta.object_id).copied().ok_or_else(|| {
                        StoreError::Corrupt(format!(
                            "live delta for {} at commit {seq} has no existing span or new_range",
                            delta.object_id
                        ))
                    })?;
                    if span_index.get(sid).is_none() {
                        return Err(StoreError::Corrupt(format!(
                            "live block {} was invalidated by splice at commit {seq} without new_range",
                            delta.object_id
                        )));
                    }
                }
            } else {
                // Tombstoned block.
                if let Some(old_sid) = block_to_span.remove(&delta.object_id)
                    && span_index.get(old_sid).is_some()
                {
                    span_index = span_index.remove_id(old_sid).map_err(|e| {
                        StoreError::Corrupt(format!("failed removing tombstoned span: {e}"))
                    })?;
                }
                let entry = blocks
                    .entry(delta.object_id)
                    .or_insert_with(|| ReplayedBlock {
                        block_id: delta.object_id,
                        kind: delta.kind.clone(),
                        range: None,
                        live: false,
                        source_revision: delta.source_revision,
                        placement_revision: delta.placement_revision,
                        section_revision: delta.section_revision,
                    });
                entry.kind = delta.kind.clone();
                entry.live = false;
                entry.range = None;
                entry.source_revision = delta.source_revision;
                entry.placement_revision = delta.placement_revision;
                entry.section_revision = delta.section_revision;
            }
        }
    }

    // Resolve final shifted positions and validate every live range against `final_source`.
    for (block_id, block) in &mut blocks {
        if !block.live {
            block.range = None;
            continue;
        }
        let sid = block_to_span.get(block_id).copied().ok_or_else(|| {
            StoreError::Corrupt(format!(
                "live block {block_id} missing from interval index after replay"
            ))
        })?;
        let tracked = span_index.get(sid).ok_or_else(|| {
            StoreError::Corrupt(format!(
                "live block {block_id} was invalidated during splice replay without identity repair"
            ))
        })?;
        // Verify exact source bounds, UTF-8 scalar boundaries, and CRLF integrity.
        final_source
            .read(tracked.range.start..tracked.range.end)
            .map_err(|e| {
                StoreError::Corrupt(format!(
                    "replayed span {}..{} for {block_id} invalid for target source: {e}",
                    tracked.range.start, tracked.range.end
                ))
            })?;
        block.range = Some(ByteRange {
            start: tracked.range.start,
            end: tracked.range.end,
        });
    }

    Ok(ReplayedDocumentState {
        document_id,
        sequence: target_sequence,
        checkpoint_sequence: checkpoint.sequence,
        source_root: final_source_root,
        source: final_source,
        blocks,
    })
}
