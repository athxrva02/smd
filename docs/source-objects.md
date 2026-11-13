# Source object format version 1

This internal W03 encoding represents exact source chunks and the persistent AVL piece tree. It is not a public `.smd` file format, a standalone workspace backup, or a durable store implementation. It does not encode document identities, proposals, history, catalog or interval metadata; W04 composes source roots with that durable metadata.

## Envelope and addresses

Each object encodes the following bytes with no padding:

| Field | Encoding |
| --- | --- |
| Domain/magic | Seven bytes `SMDOBJ` followed by NUL |
| Kind | One byte |
| Version | Unsigned 16-bit little-endian, currently 1 |
| Payload length | Unsigned 64-bit little-endian |
| Payload | Exactly the stated byte count |

The object address is SHA-256 of this complete envelope. Lengths are checked when converted to the host address space. Unknown kinds or versions and noncanonical lengths are rejected. `Object::decode` validates its header and configured limits before allocating the copied payload. Hash verification is separate: callers use `insert_verified` or the graph loader to compare an object with its expected address.

`insert_verified` compares the existing payload/envelope before deduplicating an existing address and never overwrites a conflicting object. An address mismatch rejects before insertion. Storage implementations must retain this collision check rather than treating hash equality alone as authorization to overwrite.

## Payloads

| Kind | Payload |
| --- | --- |
| 0: Empty source | Empty payload, valid only as a complete source root |
| 1: Chunk | Nonempty raw UTF-8, at most 64 KiB |
| 2: Leaf | Chunk address (32 bytes), then start, end, aggregate bytes, logical separators, trailing byte column: five unsigned 64-bit little-endian integers |
| 3: Branch | Left and right child addresses (32 bytes each), then aggregate bytes, logical separators, trailing byte column, piece count, tree height: five unsigned 64-bit little-endian integers |

Leaf payloads are exactly 72 bytes and branch payloads 104 bytes. Child references are ordered and typed: leaf references require chunks; branch references require nonempty leaf/branch nodes. Leaf slices must be nonempty and within valid UTF-8 boundaries of their chunk. Internal slices may represent pieces on opposite sides of a CRLF separator; the combined tree's line summaries count CRLF once, and public source ranges continue rejecting CRLF interiors. Branch byte/piece/height sums and AVL balance are validated before constructing the parent; line aggregates are independently derived and compared. Indexes, pointer values, reference counts and allocation addresses are never serialized.

The source primitive creates normal chunks around 16 KiB, splitting at UTF-8/CRLF-safe boundaries. The hard decoding maximum is 64 KiB even if a caller configures a larger `max_chunk_bytes`. The layout uses binary AVL branches rather than the speculative fanout-32 storage target; those layout constants were experimental, not protocol promises.

A source root is a representation digest. Identical text represented by different chunk boundaries, slices or balanced tree shapes may have different roots. It must not be advertised as SHA-256 of the flattened source. Source export/projection digests are separate streaming computations.

## Incremental export

Chunks and tree nodes cache immutable object addresses. Constructors hash inserted chunks or changed tree paths; shared old nodes reuse their addresses. `SourceBuffer::object_root` returns the cached root, or the defined empty-source address.

`export_objects(known)` returns the root plus a deterministic address-ordered map of newly required objects. A known subtree root prunes traversal of its descendants. Therefore `known` is a trust boundary: every supplied address must refer to a previously verified object whose entire dependency graph is already retained by the caller. A set of arbitrary or merely observed addresses is insufficient. Supplying incomplete dependencies can produce an incomplete export; loading then rejects missing references. W04 must persist all new objects and the referring root atomically.

Export verifies newly emitted object payloads against their cached addresses and compares duplicate payloads. It does not flatten or rehash the full document, though exporting a completely unknown root necessarily visits its complete reachable graph.

## Loading and limits

`objects::load` receives a root, an address-to-object map, and `DecodeLimits`. It verifies every reachable object's version, kind, size and content address, then checks typed references, UTF-8 slices, aggregate values, AVL balance and depth. Repeated references reuse decoded immutable nodes/chunks. A visiting set rejects cycles, and depth checks also cover reuse of a previously decoded subtree. Logical source bytes are bounded independently of unique encoded bytes, preventing a compact repeated-subtree graph from expanding beyond the configured source size.

Default limits are 100,000 reachable objects, 128 MiB of unique reachable payload, 100 MiB of logical source, depth 64 and chunks at most 64 KiB. These are explicit loader quotas, not a total resident-memory budget. Line indexes, object envelopes, decoded nodes, maps and allocator metadata consume additional memory; newline-dense chunks can require approximately eight index bytes per separator on 64-bit targets. Full-engine memory admission remains separate. A hard recursion ceiling of 128 remains in force even if the caller raises `max_depth`; the lower configured limit still applies. The loader does not allocate a flattened document.

Errors return without publishing a `SourceBuffer`. An ordinary caller-owned input object map is not mutated. Decoding source roots does not establish durable transaction or crash-recovery guarantees; those require the W04 store and its fault campaign.

## Verification

Tests cover exact Unicode/mixed-newline/large source round trips, stable deterministic re-encoding, incremental exports that retain old dependencies, corruption, missing/wrong-kind references, invalid UTF-8/slice boundaries, absurd lengths, quotas, depth and repeated-subtree logical sizes. Randomized tests feed arbitrary object bytes to the bounded decoder and round-trip Unicode edits. Work counters include payload bytes hashed, copied object/source bytes and reconstructed source/tree allocations; they are logical instrumentation rather than hooks into the system allocator.
