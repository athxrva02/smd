# Stable identity lookup through lazy positions

`SpanIndex::get(SpanId)` now returns the current tracked span without enumerating spans or rewriting all suffix offsets. `remove_id` resolves the current key and removes the span. Both operate on one immutable snapshot; old snapshots continue resolving the old positions.

## Snapshot-local routing

Each live span is also one node in the interval AVL tree. Its unique `SpanId` serves as the node's stable identity through rotations. A persistent routing map records that identity's current `Arc<Node>` and optional parent identity. The routing map also enforces live-ID membership, so no second membership set is retained.

After an update, routing repair traverses changed interval nodes. If a subtree root has the same `Arc` as the previous routing record, its contents and internal ancestry are unchanged. Repair updates that root's parent record when necessary and skips its descendants. For changed nodes, repair records the new node and visits its child roots. Invalidated and removed identities are deleted from the routing map.

A lazy suffix shift changes a subtree root's pending offset, preserving descendant nodes. Those descendants do not each need new routing records. Lookup starts with the target node's own span and follows its parent identities, accumulating the ancestors' pending lazy offsets. The node's own pending offset is already included in its stored span and is not added twice.

## Complexity and instrumentation

The interval AVL height is O(log N), and each parent record lookup in the persistent routing AVL map costs O(log N). Stable-ID lookup therefore costs O(log² N), with no interval enumeration. Routing repair examines changed path nodes and roots that were reparented, costing O(C log N) for C examined nodes. Local updates with no broad invalidation have O(log² N) routing-maintenance work. Edits invalidating or touching many spans retain the explicit affected-span costs in the [position primitive contract](position-index.md).

`routing_visits()` reports how many interval nodes were examined while repairing the latest successful update. It excludes routing-map node allocation, overlap/invalidation traversal, and lookup work. A zero-byte no-op reports zero visits. Allocation diagnostics separately count interval and routing-map tree nodes. This diagnostic is evidence about one operation, not a throughput or latency guarantee.

## Ownership and validation

Parent ancestry uses IDs, not strong parent references. Routing values retain only current reachable interval nodes. There are no pointer cycles, mutable parent links, global routing state, or unsafe code. Deleted nodes reclaim once their last retaining snapshot is dropped. A snapshot may intentionally retain earlier nodes and positions while a newer snapshot progresses.

Tests compare every live-ID lookup with ordered span enumeration after randomized lazy edits and removals, preserving and checking old snapshots. A 4,096-span structural test bounds lookup ancestry by AVL height and routing repair by a multiple of tree height. Weak-reference tests verify that obsolete roots and removed nodes are released after their retaining snapshots drop. Existing absolute-offset edit/query oracles remain independent of the routing algorithm.

Routing is an in-memory derived index. `SpanId` remains a primitive-local handle; these methods do not assign protocol block IDs, implement Markdown identity reconciliation, or establish durable identity recovery. A future store/checkpoint loader can rebuild routing from validated interval metadata rather than persisting native references.
