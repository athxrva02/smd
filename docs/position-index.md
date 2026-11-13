# Persistent metadata and position primitives

W03 now includes two standalone in-memory building blocks in `smd-text`. The sequential transaction reference engine remains independent. Neither primitive writes files, persists state, or implements Markdown identity reconciliation.

## Metadata map

`map::PersistentMap<K, V>` is an immutable ordered AVL map. `insert` replaces an existing key; `remove` preserves the root when the key is missing. `get` is an ordered lookup and `iter` returns entries in key order with an exact remaining length. Updates copy O(log N) tree nodes and share unchanged entry allocations, so keys and values do not need `Clone`. Old snapshots and references to their values remain valid.

The map supports engine metadata keyed by stable identities, but adding a map alone does not implement the engine's identity lifetime, revision, or tombstone rules. Those remain defined by the [core specification](../spec/SMD-0.1.md).

## Span index

`positions::SpanIndex` is a persistent AVL interval tree ordered by `(start, SpanId)`, with maximum-end augmentation and lazy signed offset adjustments. A persistent routing map enforces unique live span IDs without rewriting every suffix position. `SpanId` is a primitive-local `u64` handle, not a wire `BlockId` or a claim that engine identities fit in 64 bits.

Public operations are:

- `insert(TrackedSpan)`: reject reversed ranges or an already-live ID.
- `remove(current_start, id)`: remove a current positional key; a missing ID or stale start returns `MissingSpan`.
- `spans()`: enumerate all spans in current `(start, id)` order.
- `overlaps(range)`: return matching spans in the same order.
- `apply_edit(range, inserted_len)`: return a new index and pre-edit invalidated spans, retaining the original index.

Stable-ID position resolution is now supplied by a persistent [snapshot-local routing map](identity-positions.md). `get(id)` follows lazy ancestry in O(log² N) work; `remove_id(id)` resolves the current start automatically. Routing also enforces live-ID membership, replacing the earlier membership-only set. Unchanged suffix descendants retain their routing records.

An ordinary insert/remove copies tree paths. Unaffected suffix movement uses lazy subtree-root shifts; descendants are updated only as later operations visit them. Work also includes affected and boundary-touching spans, sorting retained boundary entries, and O(M log N) membership removals for M invalidated spans. Queries prune using minimum starts and maximum ends; nested or boundary-equal candidates can still cause linear visits. No blanket O(log N + output) query guarantee is claimed.

## Endpoint gravity and edit behavior

Positions are abstract byte offsets. The caller must validate source length, UTF-8 and CRLF boundaries against the appropriate source snapshot before applying an edit. Source tree edits and span edits are not yet an integrated atomic authority.

For replacing `[a,b)` with `L` bytes, each retained endpoint transforms as follows:

| Old endpoint | New endpoint |
| --- | --- |
| Before `a` | Unchanged |
| At either `a` or `b`, Left gravity | `a` |
| At either `a` or `b`, Right gravity | `a + L` |
| After `b` | Shift by `L - (b - a)` |

A positive-length span intersecting replaced bytes is invalidated. A point span strictly inside replacement is invalidated; point spans exactly at a replacement boundary follow their endpoint gravities. For insertion, spans strictly containing the insertion point are invalidated, while endpoint-only touches and exact point spans follow gravity. Any transformed span with start greater than end is invalidated. A zero-length edit inserting zero bytes is a no-op, including for spans crossing that point.

For example, inserting two bytes at position 5 leaves a span `[0,5)` unchanged when its end has Left gravity, or extends it to `[0,7)` with Right gravity. A point at 5 can remain at 5, move to 7, or expand to `[5,7)`. Right start gravity plus Left end gravity would invert that point, so it is invalidated.

This deliberately conservative invalidation requests regeneration of affected metadata. It is not permission to retarget a published block handle or reuse a retired engine identity. The engine must apply its explicit identity rules when incorporating the reparse.

For nonempty overlap queries, positive-length spans match half-open intersection and point spans match when their position is inside `[start,end)`. An empty query returns strictly containing positive-length spans and exact point spans, excluding endpoint-only touches. Invalidated spans are returned in their pre-edit `(start,id)` order. Every overflow or invalid request fails without publishing a partial new index.

## Evidence and limits

Randomized tests compare map operations with `BTreeMap`, and span edits/queries with independent absolute-offset vector oracles. Structural tests check AVL balance, ordering, augmented metadata, node sharing and old snapshots. Separate tests cover non-cloneable values, reclamation, duplicate IDs, point spans, gravity, stale removal keys, no-ops and near-`usize::MAX` overflow.

The [primitive benchmark](performance.md) includes retained-base suffix shifts, overlap queries, metadata replacement and lookup. These measurements do not establish full-engine latency, durability, memory admission, or concurrent-agent scalability. Verified source-object encoding and hashes are implemented in the [source codec](source-objects.md); complete engine accounting and integration remain future work.
