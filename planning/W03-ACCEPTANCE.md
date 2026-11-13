# W03 acceptance — 13 November 2026

W03's persistent source/position primitives and their exit checks are complete. This record covers in-memory structures and validated source object encoding; SQLite persistence and atomic source/identity publication remain W04/W05. Outstanding W01 reference-model conformance remains a gate for engine integration, not a claim established by these source tests.

| Requirement | Implementation and evidence |
| --- | --- |
| Byte/line aggregates and balanced split/merge | Source AVL, shared newline indexes; randomized Unicode bytes/ranges/line conversions in `coordinates.rs` and `persistent.rs`; structural AVL tests |
| Chunk reuse and source preservation | 16 KiB target, 64 KiB hard object chunk limit, UTF-8/CRLF-safe boundaries; old snapshot and allocation-reclamation tests |
| Persistent ID map and lazy intervals | Ordered metadata AVL; augmented interval AVL with gravity, conservative invalidation, checked suffix shifts and persistent stable-ID routing; independent vector/BTreeMap oracles |
| Efficient stable-ID positions | O(log² N) ancestry lookup; bounded repair visits and weak-reclamation tests in `positions.rs` and `identity_positions.rs` |
| Changed-path hashes | Cached SHA-256 chunk/node hashes; four-MiB local edit instrumentation asserts inserted-byte copying and bounded hashing/node allocation |
| Deterministic source objects and checked decode | Versioned domain-separated little-endian codec; typed references, exact lengths, hash verification, quotas, depth, AVL/aggregate validation and deduplication collision checks; corruption/fuzz/Unicode tests |
| Incremental object emission | Verified-known subtree pruning; `w03.rs` persists an initial four-MiB graph and incremental changes, recovers both current and old roots without source flattening during emission |
| Streaming and bounded materialization | `write_to`; `try_to_source(max_bytes)` checks reservation before copying; partial writer and over-budget tests |
| Allocation/copy/hash/depth/pieces/retention instruments | Thread-local logical node/entry/chunk/source allocation events and payload copy/hash bytes; unique retained source/chunk/index/node payload counts, height and live pieces; routing-repair visit count |
| No unsafe code | Workspace forbids unsafe in owned crates; pinned dependencies remain separately audited |

The implementation uses binary AVL nodes, not the experimental fanout-32 layout target. Layout constants are internal and revisitable through measurements. Representation roots are tree-shape-dependent SHA-256 object digests, not flattened source digests. Interval routing is derived in-memory state; native pointers are never encoded in source objects. Durable identity checkpoint serialization belongs to W04.

Validation commands: workspace formatting, strict Clippy, tests and build with `--locked`; all source property tests with `PROPTEST_CASES=4096`; specification/example/link/corpus checks; `cargo deny --locked check`; debug CI benchmark correctness smoke and release source/index benchmark smoke. Local workspace coverage is 121 tests; remote Linux/macOS execution is not asserted here.

Instrumentation reports logical events in instrumented code, excluding allocator/Arc headers, uninstrumented temporary allocations and total resident memory. Retained payload diagnostics cover the source graph, not all engine state. Decoder limits bound reachable object count/payload, logical source size, chunk size and depth; they are not an exact process-memory reservation. Full authority admission, sustained-load tail latency, disk durability and fault campaigns remain later release gates. These distinctions preserve the planned guarantees rather than inferring production readiness from primitive tests.
