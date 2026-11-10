# Implementation status

This file describes implemented behavior, separately from the proposed release contract. The project is pre-release. No performance, distributed-concurrency, or power-loss readiness claim has been established.

## Available components

| Component | Implemented | Boundary |
| --- | --- | --- |
| `smd-types` | Strict UUID/revision/path/range types, limits and errors | Lexical paths are not a filesystem sandbox |
| `smd-markdown` | Full CommonMark parse, exact source, block/outline/reference views, coverage partitions | Parser node numbers are local; GFM/incremental parsing are not enabled |
| `smd-text` | Immutable shared-source piece buffer, bounded range reads, simultaneous validated splices | Copies piece descriptors per edit; not the planned balanced tree |
| `smd-store` | Bundled patched SQLite configuration probe, effective pragma checks, transaction/reopen smoke tests | Does not persist SMD documents, identities, proposals or accepted state |
| `smd-core` | Sequential in-memory reference model, snapshot contexts, observed dependencies, proposals, nine mutation shapes, conflict handling and retry outcomes | No disk durability, daemon/parallel commit path, signed/expiring tickets, or complete retention policy |
| `smd-cli` | Source inspection/outline/range read, reference transaction demo, temporary SQLite diagnostic | File tools are read-only; no persistent workspace editing interface |

The reference model deliberately clones source/index state and fully reparses documents. It is the correctness baseline for later optimized implementations. Its process-local retry token is visibly prefixed `reference-only` and is not the protocol's authenticated durable ticket. Unsupported features fail explicitly.

Its current identity logic preserves proven replacements/moves and tombstones retired targets. A complete queryable split/merge successor graph, engine-issued scope handles, derived-artifact dependencies, event cursors, and durable retention are not implemented yet. It must not be advertised as the conforming `smd-local/0.1` authority.

## Validation evidence

The local macOS run covers pinned Rust builds, strict Clippy, schema/example checks, source/range property tests, transaction conformance scenarios, CLI integration tests, dependency advisories/licenses/sources, and SQLite startup configuration. The Linux/macOS GitHub Actions matrix is configured; it has not been executed on a remote host in this session.

Local milestone validation on 10 November 2026 uses Darwin arm64 and Rust 1.93.0. The workspace has 67 tests: 30 reference-engine scenarios, 16 Markdown tests, 10 type tests, 3 source-buffer tests, 2 SQLite tests and 6 CLI integration tests. The Markdown/type/source property tests were also run with `PROPTEST_CASES=4096`. A newly discovered nested-list/quote CRLF failure has both a deterministic regression and a retained minimized property-test seed.

The bundled SQLite diagnostic reports version 3.54.1, WAL, `synchronous=FULL` (2), foreign keys enabled and macOS `fullfsync` enabled. These are observed settings on this platform, not evidence that the entire SMD durability profile is implemented.

The parser tests all 652 pinned CommonMark 0.31.2 examples plus CRLF variants. Their expected HTML comparisons allow only the documented renderer spelling differences in [the corpus notice](../tests/fixtures/commonmark/README.md). This is not a proof that every possible Markdown document is handled correctly. Randomized campaigns currently use the development test settings; the full release campaigns in [VALIDATION.md](VALIDATION.md) remain outstanding.

The SQLite smoke test proves configured settings and ordinary commit/rollback/reopen behavior. It is not the specified crash/storage-fault/power-loss campaign. The store and core are not connected into a durable authority yet.

## Next increment

Complete reference-model conformance coverage, then implement W03's persistent balanced source/position structures and W04's versioned durable object/journal/proposal store. Connect them through W05's atomic acceptance path before exposing managed file writes. Projection, backup/recovery campaigns, daemon/MCP, load tests and real-agent evaluation remain required later work.

The specification is a target, not a checklist automatically satisfied by the presence of a Rust type or test name. Use the work plan's exit criteria when marking work packages complete.
