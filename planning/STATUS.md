# Implementation status

This file describes implemented behavior, separately from the proposed release contract. The project is pre-release. No production performance, distributed-concurrency, or power-loss readiness claim has been established.

## Available components

| Component | Implemented | Boundary |
| --- | --- | --- |
| `smd-types` | Strict UUID/revision/path/range types, limits and errors | Lexical paths are not a filesystem sandbox |
| `smd-markdown` | Full CommonMark parse, exact source, block/outline/reference views, coverage partitions | Parser node numbers are local; GFM/incremental parsing are not enabled |
| `smd-text` | Persistent AVL piece tree, byte/piece/line aggregates, indexed coordinate conversion, path-copy splits/joins, shared snapshots, bounded reads, validated simultaneous splices, streaming export, unique retained-memory diagnostics, persistent metadata map and lazy interval index | W03 primitives complete; engine integration and durable transactions remain outstanding |
| `smd-store` | Durable SQLite store (`SqliteStore` + `DurableStore` trait), checksummed v1/v2 migrations, content-addressed W03 source objects persisted before roots, HMAC-SHA-256 proposal/commit tickets with clock-regression clamping, atomic commit-batch transactions, checkpoint persistence and splice/delta replay, SQLite online backup/epoch-aware restore, integrity diagnostics, deterministic failpoints, mark/sweep GC, plus standalone `SqliteProbe` | Not yet wired into `smd-core` (W05); restart/fault-injection tests are not hardware power-loss or VFS flush-ordering campaigns (W11) |
| `smd-core` | Production library engine (`DurableEngine`, `SnapshotCatalog` via `ArcSwap`, lazy `LoadedDocument`, `ContextManager` leases/quotas/`CONTEXT_BUSY`/scopes/freeze, lock-free `PrepareMutation` for all 9 operations, bounded re-preparation, persist-before-publish via `SqliteStore`, post-acceptance `EventLog`) plus independent sequential `ReferenceEngine` oracle | Unbatched commit path, full-parse oracle, no daemon socket/admission queues (W06), file projection (W07), or CLI/MCP wiring (W08) yet |
| `smd-cli` | Source inspection/outline/range read, reference transaction demo, temporary SQLite diagnostic | File tools are read-only; no persistent workspace editing interface |

The reference model deliberately clones source/index state and fully reparses documents. It is the correctness baseline for later optimized implementations. Its process-local retry token is visibly prefixed `reference-only` and is not the protocol's authenticated durable ticket. Unsupported features fail explicitly.

Its current identity logic preserves proven replacements/moves and tombstones retired targets. A complete queryable split/merge successor graph, engine-issued scope handles, derived-artifact dependencies, event cursors, and durable retention are not implemented yet. It must not be advertised as the conforming `smd-local/0.1` authority.

## Validation evidence

The local macOS run covers pinned Rust builds, strict Clippy, schema/example checks, source/range property tests, transaction conformance scenarios, CLI integration tests, dependency advisories/licenses/sources, and SQLite startup configuration. The Linux/macOS GitHub Actions matrix is configured; it has not been executed on a remote host in this session.

Local milestone validation on 10 November 2026 uses Darwin arm64 and Rust 1.93.0. The workspace has 67 tests: 30 reference-engine scenarios, 16 Markdown tests, 10 type tests, 3 source-buffer tests, 2 SQLite tests and 6 CLI integration tests. The Markdown/type/source property tests were also run with `PROPTEST_CASES=4096`. A newly discovered nested-list/quote CRLF failure has both a deterministic regression and a retained minimized property-test seed.

The bundled SQLite diagnostic reports version 3.54.1, WAL, `synchronous=FULL` (2), foreign keys enabled and macOS `fullfsync` enabled. These are observed settings on this platform, not evidence that the entire SMD durability profile is implemented.

The parser tests all 652 pinned CommonMark 0.31.2 examples plus CRLF variants. Their expected HTML comparisons allow only the documented renderer spelling differences in [the corpus notice](../tests/fixtures/commonmark/README.md). This is not a proof that every possible Markdown document is handled correctly. Randomized campaigns currently use the development test settings; the full release campaigns in [VALIDATION.md](VALIDATION.md) remain outstanding.

The SQLite smoke test proves configured settings and ordinary commit/rollback/reopen behavior. It is not the specified crash/storage-fault/power-loss campaign. The store and core are not connected into a durable authority yet.

## Persistent source tree increment — 12 November 2026

The source primitive now uses an immutable AVL tree instead of copying every piece descriptor on each edit. Single splices copy tree paths and inserted source; unchanged subtrees remain shared. Batch edits retain original-coordinate semantics. Reads borrow single-leaf ranges or copy only the selected bytes across leaves; `write_to` streams exact bytes and propagates writer errors without flattening. Empty edits retain the original root. Leaves are not automatically coalesced, so piece count may grow with edit history; memory/fragmentation budgets and measurements remain future work.

At this milestone the workspace had 76 tests (12 source-tree tests). New coverage includes tree balance and aggregate invariants, split/join checks at every byte of a fragmented source, path-sharing checks on 8,192 pieces, reclamation after the last old snapshot drops, partial/failing writers, fragmented editing, and simultaneous Unicode batches against flat strings. Both text property tests pass 4,096 cases. These are correctness and structural complexity checks, not measured end-to-end latency/scalability results.

The sequential reference engine remains deliberately independent and uses full source clones/parses. At that milestone W03 was partially implemented: line aggregates, persistent identity/interval indexes, suffix position updates, deterministic object encoding/hashes, and allocation/retained-byte instrumentation remained. No durable authority is introduced by this increment.

## Indexed coordinates and source measurements — 12 November 2026

Each inserted source allocation now receives a shared newline-end index built in one scan. Pieces binary-search that index instead of rescanning source when split. Tree nodes maintain logical separator counts and trailing byte columns; CR, LF and CRLF each count as one separator, including CRLF formed across pieces. `line_count`, `line_column` and `byte_offset` resolve coordinates without flattening; invalid lines, byte columns, UTF-8 interiors, and CRLF interiors are rejected. Line numbering starts at one and columns count UTF-8 bytes from zero, matching the existing flat `LineColumn::at` oracle.

`retained_stats` reports unique reachable nodes, tree height, indexed chunks, full backing source bytes, and newline index bytes across a set of retained snapshots. Shared allocations are counted once. These diagnostic counts exclude allocator/Arc headers and other engine/process state; traversal is O(unique reachable nodes), not a read-path operation. A small source slice can retain its whole original source and index, which is exposed by the diagnostics rather than hidden.

At this milestone the workspace had 85 tests, including 21 source tests. Coordinate coverage includes exhaustive short separator sequences across three fragmentation shapes and randomized Unicode edit traces compared with the flat reference at every offset, in both directions. All three source property tests pass 4,096 cases. Retention tests cover union deduplication, independently indexed shared input, and small slices retaining large allocations.

The [source benchmark](../docs/performance.md) measures construction, retained-base edits, selected reads and indexed coordinates with flat-string cost baselines. It emits CSV batch-mean timing distributions and machine/build/retention metadata. Release smoke runs verify the harness; they do not pass the production release gates. Concentrated fragmentation can substantially increase selected-read work and remains an explicit workload rather than being omitted.

At that milestone persistent identity/interval indexes, lazy suffix updates/insertion gravity, object encoding/hashes, allocation-event/copy/hash counters and integrated memory admission remained. The source tree and its indexes remain independent of the sequential reference engine.

## Persistent metadata and lazy interval positions — 13 November 2026

`map::PersistentMap` now supplies an immutable ordered AVL map with path-copy updates and shared entry allocations. Keys/values do not need `Clone`. `positions::SpanIndex` adds a start-keyed augmented AVL interval tree with checked lazy suffix movement, explicit endpoint gravity, half-open/point overlap queries, and conservative affected-span invalidation. Its persistent membership set enforces unique live IDs without copying every suffix offset. Missing/stale removal keys, duplicate IDs, reversed ranges and overflow reject atomically. The [primitive contract](../docs/position-index.md) explains boundary behavior and limits.

At this milestone the workspace had 105 tests, including 41 source/metadata/index tests. Independent map traces match `BTreeMap`; independent interval traces match absolute-offset vector oracles, including mixed inserts/removals/edits. Structural tests check ordering, balance, augmented lazy metadata, old snapshots, and subtree sharing on thousands of entries. All eight source/map/position property tests pass 4,096 cases. Source/index benchmarks now also cover retained-base suffix shifts, overlap queries and map replacement/lookup, with matching flat-vector or `BTreeMap` cost baselines.

These are source-independent position primitives, not the production document model. They do not validate source bounds or UTF-8/CRLF, assign Markdown identities, or combine a source change and metadata change into a durable atomic transaction. At that milestone membership mapped IDs only and efficient stable-ID-to-current-position resolution was outstanding. Query pruning may visit many nested or boundary-equal candidates. At that milestone deterministic object encoding/hashes and complete allocation/copy/hash instrumentation also remained. Integrated authority admission and W04 durability were not implemented beyond the SQLite probe.

## W03 complete — 13 November 2026

All W03 primitive outputs and exit checks are implemented: bounded UTF-8/CRLF-safe chunks, cached path hashes, deterministic versioned source objects with quota/depth/type/hash validation, persistent metadata and interval indexes with O(log² N) stable-ID routing, explicit gravity and lazy suffix movement, bounded materialization, streaming export, and allocation/copy/hash/retained-payload diagnostics. The [acceptance record](W03-ACCEPTANCE.md) maps each requirement to implementation and tests.

The workspace has 121 tests. New tests cover corrupted and malformed objects, incremental source emission/reload, Unicode graph round trips, bounded allocation, route lookup/repair, and reclamation under old snapshots. Expanded source property campaigns use 4,096 cases. The dependency audit passes after adding the pinned SHA-256 implementation. No unsafe owned code, durable transaction authority, production admission policy, or end-to-end performance claim is introduced by W03.

## W04 complete — 26 December 2026

All W04 durable SQLite store outputs and exit checks are implemented: all 15 logical `STORAGE.md` tables plus checksummed v1/v2 migrations, immutable source object persistence verified before referring roots, RFC 2104 HMAC-SHA-256 proposal/commit tickets with RFC 8785 bounded request digests and clock-regression clamping, atomic commit-batch transactions, checkpoint persistence and `SpanIndex`-backed splice/delta replay, SQLite online backup and epoch-aware restore, full integrity diagnostics, deterministic failpoints (including simulated `ENOSPC`), and mark/sweep object GC. The [acceptance record](W04-ACCEPTANCE.md) maps each requirement to implementation and tests.

The workspace has 143 tests (24 in `smd-store`, including ticket/replay property tests and deterministic fault/corruption/backup/migration suites). No unsafe owned code or new external crates were introduced. Software fault-injection and restart tests are explicitly distinguished from OS/power-loss VFS campaigns (W11), and the store is not yet connected to `smd-core`'s commit pipeline.

## W05 complete — 26 December 2026

All W05 contexts and atomic mutation engine outputs and exit checks are implemented in `smd-core`: immutable `WorkspaceSnapshot` publication via `ArcSwap`, lazy `LoadedDocument` materialization from `SqliteStore` roots/checkpoints, `ContextManager` leases/quotas/`CONTEXT_BUSY`/deterministic `ScopeHandle` guards/freeze, lock-free `PrepareMutation` covering all nine mutation shapes and tombstones, final revalidation with bounded same-document re-preparation (`PREPARATION_RETRY` without ticket consumption), persist-before-publish crash boundaries with `recover()`, and post-acceptance `EventLog` invalidation cursors. The [acceptance record](W05-ACCEPTANCE.md) maps each requirement to implementation and tests.

The workspace has 152 tests (39 in `smd-core`: 30 reference-model tests, 4 snapshot/context tests, and 5 durable-engine/crash/concurrency/differential tests). `ReferenceEngine` remains untouched as the independent behavioral oracle.

After W05, `DurableEngine` was corrected to advance `section.content` only when a section's own text, level, parent or child sections change, as `ReferenceEngine` already did for content. Previously any edit in a document advanced it for every section, so a section read was rejected after an unrelated edit elsewhere in that document.

Both engines now advance document `scope.membership` when any section is added, removed, reordered, reparented or changes level. Previously only top-level sections counted, so a proposal based on an outline could commit after a nested section had been added. As a consequence, a top-level section insert or move is also rejected if a nested section was added after its expected membership revision. The workspace has 159 tests.

## Next increment

Implement W06 (`smd-daemon`: owner lockfile, owner-only Unix socket framing, bounded worker/admission queues, snapshot cache eviction/reclamation, safe shutdown, health/metrics), followed by W07 (file projection and editor reconciliation) and W08 (CLI/RPC/MCP adapters wired to `DurableEngine`).

The specification is a target, not a checklist automatically satisfied by the presence of a Rust type or test name. Use the work plan's exit criteria when marking work packages complete.
