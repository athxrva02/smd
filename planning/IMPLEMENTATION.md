# SMD implementation plan

Status: coding-ready work breakdown, 9 November 2026. Implement [core](../spec/SMD-0.1.md), [protocol](../spec/PROTOCOL.md), and [storage](../spec/STORAGE.md) in that order of authority. This plan does not authorize weakening guarantees to achieve a benchmark. No production engine code exists yet.

## 1. Chosen implementation

Build the memory-resident design with SQLite durability first. Rust is selected for ownership, predictable native data structures, and embedding; it is not itself evidence of superior end-to-end speed. Keep parser/transport/string conversions visible in profiles. Use one workspace authority and one durable writer, with bounded parallel preparation and immutable read snapshots.

The first release ships a library, local daemon, CLI, and thin MCP adapter. Linux x86-64 and macOS arm64 are required release platforms. Windows, authenticated public networking, independent offline replicas, shared-memory transport, automatic semantic merge, and custom storage are follow-on profiles, not hidden requirements of v0.1.

## 2. Repository structure to create

```text
Cargo.toml                         # workspace + lint/features profiles
Cargo.lock
rust-toolchain.toml
crates/
  smd-types/                       # IDs, revision keys, errors, wire DTOs, limits
  smd-text/                        # source tree, spans, lazy interval index, hashes
  smd-markdown/                    # parser adapter, outline, identity, invalidation
  smd-store/                       # durable traits, SQLite migrations, backup/GC
  smd-core/                        # contexts, proposals, prepare/commit, snapshots
  smd-daemon/                      # socket framing, admission, workers, lifecycle
  smd-cli/                         # user commands and structured outputs
  smd-mcp/                         # thin adapter, no alternate mutation logic
tests/
  conformance/                    # spec vectors and reference interpreter
  fixtures/                       # Markdown/source/identity/migration corpora
  fault/                          # deterministic store/projector failpoints
  interop/                        # CLI/RPC/editor-save behavior
bench/
  traces/                         # seeds and operation distributions
  scenarios/                      # machine-readable benchmark configs
  agents/                         # controlled task definitions and scoring
  reports/                        # immutable evidence manifests and summaries
tools/                            # corpus/schema/report validation helpers
```

Crate dependencies are acyclic: types → text → markdown; types/text → store; all feed core; core feeds daemon/CLI/MCP. Store does not call parsers, network, or models. Text does not depend on SQLite. Wire DTOs do not expose native pointers or third-party parser structs. Begin with fewer internal modules if crate overhead obstructs work, but preserve these boundaries.

## 3. Interfaces to stabilize early

| Interface | Required responsibility |
| --- | --- |
| `SourceTree` | Exact byte length/read/splice, line conversion, persistent roots, object emission, integrity validation |
| `ParserAdapter` | Full parse and optionally incremental parse; semantic tree, lossless coverage, references, source ranges |
| `IdentityResolver` | Explicit mapping through managed edits, lineage, tombstones, ambiguity reports |
| `SnapshotCatalog` | Atomic current root, immutable historical root lookup, cache/pin admission |
| `ContextManager` | Leases, dependency accumulation, deterministic freeze, limits |
| `PrepareMutation` | Resolve/validate operations and return prepared roots plus exact preparation versions |
| `DurableStore` | Bootstrap/load roots, retain proposals, lookup outcomes, atomic commit batch, checkpoints, backup, retention |
| `CommitCoordinator` | Fair order, final predicate validation, sequence assignment, durable publish, uncertainty handling |
| `Projector` | Known-base checks, observation preservation, safe materialization, intent acknowledgment |
| `DerivedIndex` | Snapshot coverage, bounded queries, dependency guards, invalidation and rebuild |
| `Clock` / `IdSource` / `Failpoint` | Deterministic tests without changing production semantics |

Every interface has a clear byte/memory ownership contract. A returned native slice cannot outlive its pinned root. Blocking storage/parser work stays off the transport executor. Errors distinguish final semantic conflicts from transient preparation/overload failures.

## 4. Ordered work packages

### W00 — Reproducible foundations and dependency lock

Prerequisite: specification review. Outputs: Cargo workspace, exact toolchain/lock, CI matrix, formatting/lint/security policy, feature flags, evidence directory format.

- Check candidate library MSRVs against Rust 1.93.0; upgrade the pinned toolchain explicitly if necessary.
- Pin pulldown-cmark, ArcSwap, imbl, rusqlite/bundled SQLite and cryptographic/transport libraries. Record licenses, transitive native code, build flags, and a current dependency audit. Reproducible builds never resolve `latest` at runtime.
- Verify patched SQLite and effective durability pragmas on both OS families; include a startup diagnostic test.
- Establish deny-by-default unsafe code for owned crates, with any later unsafe code isolated and justified. Dependencies/native SQLite remain part of the audit surface.
- CI starts with formatting, clippy, unit/integration tests, schema tests, and build of all binaries. Pin corpus revisions and report build/tool/parser/store versions.

Exit: clean checkout builds identically from the lockfile on both platforms; mandatory dependencies are available; the spec examples pass schema validation. Dependency incompatibility is resolved before data-layout implementation.

### W01 — Contract fixtures and reference interpreter

Prerequisite: W00. Outputs: in-memory, sequential, deliberately simple implementation using flat source strings and full parse; conformance case format.

- Implement ID/revision types, overflow checks, errors, limits, path validation, and dialect enumeration.
- Create fixtures for every operation, predicate, no-op, split/merge lineage, repeated text, and conflict precedence.
- Model one workspace sequence and exact-source maps without optimization. Supply deterministic clocks and ID generation in tests.
- Add trace execution for paired baseline/optimized comparison and shrinkable counterexamples.

Exit: fixtures include positive and negative cases for every normative operation and G01–G12. The reference interpreter is a behavioral oracle, not a speed baseline presented as a production competitor.

### W02 — Exact-source Markdown adapter

Prerequisite: W01. Outputs: CommonMark block/outline/reference views and explicit trivia coverage.

- Adapt offset events while retaining original bytes; detect and represent source gaps/reference definitions omitted by semantic events.
- Define sibling gap ownership, document-level outline behavior, source coordinates, UTF-8/CRLF boundaries, BOM handling, empty/large lines.
- Implement full parse, reference dependency extraction, deterministic shape checks, and identity matching through explicit managed splices.
- Compare semantic output with pinned CommonMark vectors and independent renderer/parser results; classify any disagreement before enabling affected mutations.
- Preserve unsupported extension bytes; do not advertise their semantics. Enable optional GFM features only after separate fixtures pass.

Exit: no-op round trips are byte-exact; all source bytes are accounted for; fixtures cover malformed fences, setext headings, lazy containers, duplicate reference labels, raw HTML and repeated headings. Syntax highlighter output is never used as the correctness oracle.

### W03 — Persistent source and position structures

Completed 13 November 2026: [primitive acceptance evidence](W03-ACCEPTANCE.md). Production engine integration and durable transactions remain W04/W05.

Prerequisite: W01; integrate W02 after primitives work. Outputs: immutable piece tree, persistent ID map, interval indexes, deterministic object encoding.

- Implement byte/line aggregates, balanced splits/merges, chunk-slice reuse, and bounds-checked decoding.
- Path-copy changed nodes; maintain hashes only for changed paths. Add streaming reads/export and optional flattening under explicit memory reservation.
- Implement lazy suffix position updates and insertion gravity; verify against flat-string/absolute-offset reference after every random edit.
- Test old snapshots remaining readable after new edits and object reclamation under stalled readers.
- Instrument allocation count, unique retained bytes, bytes copied/hashed, tree depth, and live pieces.

Exit: randomized Unicode traces match reference bytes/ranges/line conversions; no full-document cloning on ordinary source splice; no unsafe code is required. A simpler array index may remain behind a reference feature, never mislabeled optimized.

### W04 — Durable SQLite store

Completed 26 December 2026: [durable store acceptance evidence](W04-ACCEPTANCE.md). Connecting the store into the production mutation engine remains W05; hardware/VFS power-loss campaigns remain W11.

Prerequisites: W00–W03 object/identity encoding. Outputs: migrations, durable roots, proposal/attempt persistence, commit-batch transaction, backup/check.

- Implement logical tables/indexes from storage design with constraints and statement caching.
- Persist immutable objects before referring roots in the same database transaction; verify hashes and typed references on load.
- Implement proposal tickets and commit tickets, HMAC verification, original-outcome persistence, bounded request digests, and clock regression behavior.
- Add checkpoint loading/writing, backup API, schema migration fixtures, disk-full/rollback fault points, and integrity diagnostics.
- Prohibit direct file copying of a live WAL database as a supported backup path.

Exit: retained proposals and accepted commits survive restart; duplicate tickets do not duplicate effects; interrupted transactions recover all-or-none. Verify source/identity replay from an older checkpoint and corruption detection. Process-kill evidence is labeled separately from power-loss evidence.

### W05 — Contexts and atomic mutation engine

Completed 26 December 2026: [contexts and atomic engine acceptance evidence](W05-ACCEPTANCE.md). Daemon lifecycle/admission (W06), file projection (W07), and CLI/RPC/MCP wiring (W08) remain next.

Prerequisites: W02–W04. Outputs: full library API with immutable roots and single commit sequencing.

- Implement context leases, quota accounting, lazy document load, read-set generation and freeze, section/reference/catalog dependencies, and conservative query guards.
- Implement every mutation with expected revisions, overlap detection, postconditions, explicit new IDs, and tombstones.
- Prepare outside writer; final revalidation distinguishes stale premises from independent changes; bounded re-preparation uses the same proposal/ticket.
- Persist before atomic root publication. Simulate crash/error between every durable/publication/response boundary.
- Publish versioned invalidation events only after acceptance; preserve original outcomes under retries and disconnects.

Exit: deterministic scheduled concurrent traces match reference outcomes; independent cross-document changes succeed; same-paragraph conflicts are explicit; multi-document API snapshots never show half a transaction. Initial implementation is unbatched; batching is a later optimization.

### W06 — Daemon lifecycle, memory, and admission

Prerequisite: W05. Outputs: owner lock, worker queues, snapshot cache, safe shutdown, health/metrics.

- Bind owner-only Unix socket; check peer identity; never start a public listener implicitly.
- Bound worker count by CPU and memory reservation, initially `min(4, available_parallelism)` with explicit override for measurement.
- Implement count/byte queue caps, per-principal round-robin scheduling, cancellation before commit, and uncertainty resolution after commit begins.
- Add context expiry, unpinned eviction, asynchronous bounded reclamation, checkpoint backpressure, WAL maintenance, and degraded health states.
- On shutdown: stop admission, drain or preserve in-progress durable operations, record recoverable intent, close connections, release lock last. A timeout never rewrites commit outcome.

Exit: overload remains bounded and observable; a slow client cannot stall unrelated readers; second authority fails safely; memory/candidate reservations release after cancellation/error. Include 30-minute saturation runs before optimizing throughput.

### W07 — File projection and editor reconciliation

Prerequisites: W04–W06. Outputs: exact Markdown files, watcher, base-aware save path, backup-safe observations.

- Implement durable projection intents and per-document serial jobs with debounce/coalescing/flush.
- Validate root-relative paths and use no-follow/exclusive temp operations; test case collisions, symlinks, permissions, path changes, and files disappearing mid-job.
- Preserve observed variants before reconciling; attempt only proven non-overlap when base known; otherwise block projection and retain alternatives.
- Implement temp-file flush/rename/directory flush and crash reconciliation. A job for revision N cannot acknowledge N+1.
- Base-aware editor adapter returns normalized conflict data, receives versioned changes, and allows explicit user merge. Initial conformance uses a simulated editor; a VS Code integration is an optional UI deliverable after protocol stability.

Exit: ordinary file reads/rendering/Git diffs remain useful; exact bytes survive export; stale-base scenarios have documented outcomes; racing unmodified editors are tested without asserting impossible watcher guarantees. Large-file write amplification and file-visible latency are reported.

### W08 — CLI, RPC, and MCP adapters

Prerequisites: W05–W07. Outputs: complete local user/agent interface and integration fixtures.

- Implement negotiation, framing limits, version checks, JSON-RPC result/error mapping, snapshot cursors, and source chunking.
- CLI reads mutation JSON from file/stdin, emits documented exit codes, and stores private ticket files with restricted permissions.
- Context lifecycle automatically closes on normal library scope exit; disconnect grace/expiry is bounded and does not abandon retained proposals.
- Add MCP tools by forwarding library DTOs. Tool responses include exact errors and observed coverage, without model-driven automatic merges.
- Cross-test native, CLI, RPC, and MCP operations against identical fixtures. Fuzz frame decoding and unknown fields/version cases.

Exit: a scripted agent performs outline → selective read → propose → commit → flush, recovers an interrupted response with its original ticket, and handles stale input using a new proposal.

### W09 — Snapshot-aware retrieval and derived state

Prerequisites: W05/W08. Outputs: lexical search, index watermarks, dependency artifacts, source-first context bundles.

- Implement scoped lexical search on immutable indexed snapshots. Refuse unsupported historical coverage rather than return current data for an old context.
- Start conservative search dependency guards; measure false-conflict rate. Exact source paths and `read` remain available without the index.
- Add artifact records with generator/config/input versions, evaluated freshness, explicit stale output, and coalesced bounded rebuild jobs.
- No synchronous embedding/model work in commit path. Generated summaries/embeddings are opt-in later modules, with model availability/cost/fidelity measured independently.

Exit: a concurrent source update cannot publish an obsolete summary as current, search pagination is coherent, phantom changes invalidate guarded proposals, and index rebuilding never changes accepted content.

### W10 — Optimize proven bottlenecks

Prerequisites: W03–W09 baseline profiles and correctness gates. Outputs: measured optimizations behind individual switches.

- Profile lookup, parsing, interval movement, hashing, store flush, serialization, and full-file projection separately.
- Add safe incremental parsing with full-parse differential testing and fallback. Track common local-edit invalidation size and global reference/fence cases.
- Enable bounded group commit after per-member validation/publication/idempotency tests pass.
- Tune allocation arenas, prepared statement reuse, source chunk size, cache budgets, and worker count using benchmark sweeps.
- Keep optimizations whose whole-path measurements improve the intended workload without violating memory/tail-latency gates. Record negative results as well.

Exit: all required measured SLOs in validation plan pass; workload tradeoffs are documented; regressions are attributable to one feature flag or change. A custom backend is not a substitute for missing parser correctness.

### W11 — Recovery, retention, and security hardening

Prerequisites: W04–W10. Outputs: fault campaign, restore drills, verified GC and migration, bounded abuse behavior.

- Test data/flush faults, committed-before-response, projector stages, corrupt/truncated objects, stalled checkpoints and disk exhaustion.
- Mark/sweep under concurrent new roots/pins; preserve retained identity/ticket/proposal semantics and published watermarks.
- Restore backups into isolated workspaces; verify content/IDs/history and new epoch when rolling back accepted state.
- Fuzz parsers/decoders/path handling, test malicious bundle paths/sizes, and review secrets/logging/HTML/executable-validator boundaries.
- Add explicit support/limitation matrix per filesystem and OS. Investigate every observed acknowledged-data-loss or corruption case before proceeding.

Exit: fault gates pass and recovery runbooks are reproducible. An unresolved data-loss bug blocks release even when throughput is excellent.

### W12 — Real-agent effectiveness experiment

Prerequisites: W08–W11. Outputs: matched-budget task runs and scored evidence, not marketing anecdotes.

- Use requirements/code/runbooks and sources/claims/reports tasks from validation plan.
- Compare strong indexed Markdown, SMD, and SMD with read dependencies disabled; add summary ablation separately if summaries exist.
- Pin model/configuration and task seeds; use private holdout tasks; independently score correctness and human interventions.
- Separate simulated 100/500-client load capacity from real-agent team results. Publish token, cost, retry and completion distributions, including failures.

Exit: no material correctness regression and at least one predeclared meaningful efficiency/reliability improvement with uncertainty estimates. If absent, report the result and revise the product hypothesis before making effectiveness claims.

### W13 — Release candidate and packaging

Prerequisites: all required gates. Outputs: versioned binaries/library, signed/checksummed artifacts, docs, compatibility report and evidence manifest.

- Freeze protocol/store identifiers; verify backward-compatible fixtures and upgrade from every previously published store version.
- Run clean-machine install/export/backup/restore and ordinary-editor smoke scenarios on both OS targets.
- Publish supported workload envelope, durability settings/hardware, measured limits, known issues, and recovery instructions.
- Require complete conformance mapping and zero unresolved severity-1 safety bugs. Draft maturity is explicit if any gate remains unmet.

Exit: release artifact is reproducible, recoverable, supported within the tested envelope, and makes no unmeasured “unlimited agents” claim.

## 5. Follow-on work with explicit gates

| Work | Trigger | Required new specification/evidence |
| --- | --- | --- |
| Specialized journal/mmap snapshots | Store overhead remains material after memory path/batching | Same semantics, full fault/recovery campaign, meaningful end-to-end gain over SQLite |
| Shared-memory IPC | Transport/encoding dominates useful local calls | Lifetime/version/security contracts; multi-process crash tests; source-size crossover |
| Authenticated remote gateway | Real multi-host clients need one shared authority | TLS/auth, quotas, retries, network uncertainty, access controls; unchanged authoritative semantics |
| Multiple authorities/sharding | One workspace's commit path saturates required load | Routing, transaction ownership, cross-shard coordination and partition behavior |
| Offline replicas/CRDT drafts | Disconnected authoring is a product requirement | Causal identity, merge behavior, compaction/frontiers, authorization, draft-to-authority validation |
| Editor extension | Raw save conflicts materially obstruct adoption | Base revision tracking, buffer/undo/cursor integration, reconnect behavior |

## 6. Coding start and review checkpoints

First coding increment is W00–W02: dependencies, source/identity types, executable contract fixtures, simple reference model, and full parser adapter. It ends with a small local demo that reads exact blocks and proves round-trip behavior. The second increment adds persistent text/store and restarts. The third adds contexts/transactions and concurrent clients. File projection and adapters follow once accepted-state recovery is reliable.

At each checkpoint update the specification if evidence changes a design, add the corresponding fixture, then implement it. Record revisions with concrete reasons; do not silently change conflict or durability semantics to make a test pass. Estimates should be produced after W02 measurements, since incremental parsing and platform projection are the largest uncertainties. No calendar completion promise is assumed by this work breakdown.
