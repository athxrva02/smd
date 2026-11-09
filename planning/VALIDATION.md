# SMD evaluation, capacity envelope, and release gates

All numerical targets below are proposed engineering gates. No result has yet been measured. A release can report a failed target and remain experimental; it cannot present that target as achieved.

## 1. Evidence principles

Correctness gates precede speed comparisons. Compare equal operation semantics, durability, output bytes, and conflict policies. Measure native engine, local socket, and full agent workflow separately. Report rejected requests independently from accepted changes; quickly rejecting all work is not useful write throughput.

Each report MUST identify source commit, toolchain/lockfile, OS/kernel/filesystem, CPU/RAM/storage, power/thermal conditions, dependency/parser/store versions, configuration, corpus and seed, warmup/duration/repetition count, offered load, actual throughput, response sizes, durability settings, background tasks, errors, and raw histogram/trace artifacts. Capture benchmark-driver CPU saturation too.

No benchmark may substitute `synchronous=OFF/NORMAL` or memory-only acceptance for the specified durable mode. Default macOS full flush settings are measured as shipped. Store uncertainty, projector lag, checkpoint/GC pauses, and memory reclaim count toward their appropriate full-path metrics.

## 2. Conformance mapping

| Guarantee | Minimum required test families |
| --- | --- |
| G01 | Import/export exact bytes across empty/BOM/newline/Unicode/opaque-extension corpora |
| G02 | Local replacements, authorized restructures, source outside-effect checks |
| G03 | Rename/move/copy/split/merge/delete/repeated text and checkpoint restart |
| G04 | Snapshot reads, pagination, loading old roots after newer commits |
| G05 | Stale target, stale requirement, reference-definition changes, query phantoms |
| G06 | Multi-document atomic publication, group commit and deterministic histories |
| G07 | Durable store fault injection, process/OS termination and restore evidence |
| G08 | Retry before/after response, request mismatch, expiry, restart, clock regression |
| G09 | Retention acknowledgment, proposal recovery, pinning/expiry, outcome retention |
| G10 | Queue/memory limits, expired cursors, unavailable indexes, projection blockage |
| G11 | Plain editors, cat/search/render/Git/source-only copies |
| G12 | Unknown fields/versions/operations and malformed frames rejected without mutation |

Maintain one fixture ID per requirement edge case with expected bytes, identity lineage, revision changes, result/error, and durable side effects. Use a serialized reference interpreter and deterministic scheduled concurrency. For recorded histories check monotonic revisions, read snapshots, and legal commit linearization; do not infer serializability of unobserved external reads.

## 3. Property and differential campaigns

Required randomized campaigns:

- At least 100,000 generated source-edit traces with reproducible seeds, Unicode/mixed line endings, insert/delete/move, and snapshot retention. Compare piece-tree bytes/ranges to flat reference after each operation.
- At least 10,000 scheduled transaction traces with 2–16 actors, dependent reads, target contention, no-ops, retry tickets, context expiry and multi-document operations. Compare outcomes/reference state.
- Incremental parser campaign of at least 100,000 mutations with full parse after each mutation; zero unexplained structural/reference/identity mismatches.
- Decoder/path/schema fuzzing, including invalid sizes, nesting, UTF-8, ranges, reference cycles, and malformed object graphs. A release candidate runs each supported fuzz target for at least 12 CPU-hours; time is evidence budget, not proof of completeness.

Always persist and shrink failures into regression fixtures. Failure-free counts are not mathematical proofs. Sanitizers/Miri apply where the toolchain supports the selected dependency boundary; native SQLite/C code needs its own sanitizer build where feasible.

## 4. Fault matrix

Inject failure before/after each proposal write, object insert, version insert, idempotency outcome, DB commit, snapshot publication, response, temp-file write, file flush, rename, directory flush, and projection acknowledgment. Include incomplete reads/writes, ENOSPC/EIO, permission changes, corrupted objects, checkpoint interruption and concurrent pin/GC.

For each injected fault restart and verify exact accepted state, all durable acknowledged proposals/commits, original retry outcome, source/identity consistency and projection reconciliation. Default campaign: every deterministic failpoint at least once per relevant operation plus 10,000 seeded randomized crash/retry cycles. Retained history must be sufficient to verify every acknowledged transaction in that run.

Distinguish process kill (OS cache remains), abrupt VM/OS termination, and modeled persistent-write/flush faults. Use a SQLite VFS test shim or equivalent controlled storage environment for ordering/flush cases. Publish the exact coverage; do not label kill-only tests power-loss safe. Physical device testing is supplementary and cannot prove a dishonest controller will honor flushes.

Run restore drills from live backups while work continues, then verify backup snapshot coherence. Copying an active DB file without its WAL is a negative test, not a supported backup mechanism. Test GC against concurrent new roots and pins; old checkpoint removal cannot strand recoverable accepted state.

## 5. Benchmark baselines

| ID | Variant | Purpose |
| --- | --- | --- |
| B0 | Ordinary Markdown, good range/search tools, correct coordinated durable writes | Existing file workflow |
| B1 | Indexed Markdown and optimistic transactions via SQLite | Strong useful baseline, matching mutation semantics |
| B2 | SMD immutable native state with SQLite durability | Proposed shipping architecture |
| B3 | Same SMD API/state with custom store | Later experiment isolating storage replacement |
| F0 | In-memory-only reference/engine | Theoretical service floor; never compared as equally durable |

For B0/B1 unsupported SMD semantics, report unsupported capability and use the overlapping task subset for latency. Do not attribute better correctness solely to faster hardware or a weaker competing implementation. Every optimization has an on/off comparison: source structure, incremental parser, group commit, memory cache, transport, and summaries where present.

## 6. Workloads and rates

| ID | Corpus / distribution | Offered load |
| --- | --- | --- |
| P-small | 100 documents × 100 KiB, realistic headings/lists/code, 100 clients | 1,000 reads/s of 4 KiB + 100 durable 1 KiB independent edits/s |
| P-single | One 2 MiB document, independent target blocks, 100 clients | 500 reads/s + 20 durable edits/s |
| P-hot | Same 2 MiB document, 90% writes target one paragraph | Rate sweep; conflict recovery and useful acceptance measured separately |
| P-large | One 100 MiB document, mixed short and very long blocks | 100 reads/s + 1 edit/s; include fence/global-definition invalidation |
| P-catalog | 100,000 documents × approximately 2 KiB, lazy loading | 1,000 reads/s over seeded locality and uniform distributions |
| P-history | P-small after 100,000 and 1,000,000 operations | Same reads/writes; record checkpoint/GC debt and disk size |
| P-overload | P-small with 500 clients and rate sweeps to 2× observed saturation | Memory/queue bounds, fairness, cancellation and recovery |

For 500 clients raise advertised context cap to 1,024 and record configuration. Every workload runs both byte-random synthetic and realistic Markdown corpus variants where applicable. Generate exact changes ahead of timed runs where model inference is irrelevant. Keep background projections enabled for full-product measurements; also report an engine-only run to isolate their cost.

Latency is from scheduled request arrival to completed outcome, including queue time; record service time separately. Use open-loop load generation and missed-schedule accounting to avoid coordinated omission. The design is informed by [wrk2's latency discussion](https://github.com/giltene/wrk2), although the native/socket harness need not use an HTTP load tool.

Warmup 30 seconds, measured run 5 minutes, at least five repetitions with randomized variant order. Add a 60-minute mixed-load soak with checkpoints, context expiry, projection and GC. Publish medians and confidence intervals across independent runs; do not hide the worst run. If sample counts cannot support a percentile, report insufficient samples.

## 7. Proposed engine release gates

Reference hardware: a declared 8-or-more-core machine, 16 GiB RAM, local SSD, no swapping, fixed OS/filesystem, engine budget 512 MiB excluding page cache. Linux and macOS results are separate; every claimed platform must pass its own shipped configuration. These are product goals awaiting baseline calibration; a change requires recorded justification before evaluating the replacement.

| Metric | Gate |
| --- | --- |
| P-small warm native 4 KiB read | p95 ≤ 1 ms, p99 ≤ 5 ms |
| P-small local socket 4 KiB read | p95 ≤ 5 ms, p99 ≤ 15 ms |
| P-small accepted durable edit | p95 ≤ 25 ms, p99 ≤ 100 ms at stated offered rate; ≥99% of valid independent requests succeed without client rebase |
| P-single independent durable edits | p95 ≤ 50 ms, p99 ≤ 200 ms; internal re-preparation frequency disclosed |
| P-large ordinary local edit | p95 ≤ 1.5 s; pathological broad invalidation reported separately, never hidden |
| Warm read scaling | P-large/P-small selected-block read p95 ratio ≤ 3 at matched read-only rate/residency; cold misses measured separately |
| Small-file overhead | Open/read/export p95 no worse than 2× B1; absolute difference disclosed |
| Projection P-small | 99% of accepted document revisions materialized or superseded by a newer projection within 1 s when uncontended/healthy |
| Current warm startup | ≤ 2 s for P-small catalog service; P-catalog catalog service ≤ 10 s; first document load reported separately |
| Checkpoint recovery | ≤ 10 s P-history catalog service on reference host; report per-document first-load latency and replay bytes |
| Load stability | No positive unbounded queue/memory slope over soak; no swap; accounted memory within configured budget and process RSS/peak disclosed |
| Reliability | Zero observed G01–G12 violations and zero unexplained integrity/acknowledged-data-loss events |

Native timing includes library boundary but not JSON; socket timing includes encoding/decoding and queueing. Durable latency ends at acknowledgment; file visibility is a different metric. Throughput gains cannot come from disabling projection permanently or omitting its debt. Record CPU, allocations, bytes copied/hashed, read/write amplification, WAL size, parse invalidation bytes, and projection bytes per accepted edit.

## 8. Real-agent study

Task family S: requirements change → implementation plan/code → runbook/test evidence. Include an interleaving update that changes a premise while an agent works. Task family K: source collection → claim synthesis → report revision after evidence changes. Include contradictory evidence and superseded information. Use a held-out realistic task set, not only scenarios engineered to favor SMD.

Compare B1, B2, and B2 with context dependency validation disabled; summaries are a separate ablation. Use 1, 4, and 8 real agents where task decomposition permits it. Storage-only 100/500-client experiments are not real-agent claims. Pin model/provider version, temperature, harness/tool descriptions, compute/token budget, scoring rules and stopping conditions. Randomize condition order and use matched task instances with isolated starting state to avoid learning contamination.

Begin a 10-task pilot per family to estimate variance and refine task instrumentation; do not use it as final efficacy evidence. Pre-register primary metrics and meaningful differences before holdout runs. Plan at least 50 matched tasks/family and multiple seeds; perform power analysis from pilot variance and increase runs if necessary rather than assuming 50 proves an effect.

Primary metrics: independently verified task success and critical stale-assumption errors. Secondary: human interventions, total tokens/cost, elapsed time, retries, conflicts correctly resolved, and missing/incorrect evidence links. Deterministic checks and blinded human review anchor scoring; model judges are supplementary. Publish paired confidence intervals and all timeouts/failures.

Suggested efficacy criterion: no more than a pre-registered 5 percentage-point task-success regression, and either at least 20% fewer total input tokens/retries or at least 50% fewer critical stale-assumption errors on affected tasks, with uncertainty intervals supporting the claim. Those margins are hypotheses; if the study is underpowered or the interval crosses them, report inconclusive. A faster microbenchmark alone does not pass this gate.

## 9. Later custom-storage gate

Only compare B3 after B2 passes conformance. Use the same persistent object graph, parser, read validation, projection, durability and API. Profile store share of time first. Require at least 20% whole-path p95 improvement or a documented required-capacity increase on two representative write/recovery workloads, without >10% p99/memory regression on the rest, plus the full fault/migration/backup campaign.

The threshold is a decision rule, not a predicted benefit. If storage is 5% of end-to-end time, eliminating it entirely can improve total elapsed time by at most about 5.3%; this follows directly from the remaining 95% of work. Shared-memory IPC, mmap, SIMD and io_uring have equivalent measured decision gates appropriate to the component they replace.

## 10. Release evidence checklist

- Complete requirement-to-fixture mapping and parser dialect conformance report.
- Dependency/toolchain lock, patched SQLite evidence, platform support matrix.
- All fault seeds/failpoints, restore/GC/migration reports and unresolved issues.
- Benchmark configurations, raw traces/histograms, repeated-run uncertainty and workload envelope.
- Real-agent outcomes and scope-qualified product claims, or explicit experimental efficacy status.
- Source compatibility/editor reconciliation demos and projection limitation documentation.
- Backup/restore/operator runbooks, quota defaults, monitoring and reproducible installation.

Any acknowledged-data-loss, silent retargeting, half-published API transaction, stale committed declared dependency, or retry double-application is a release blocker. Experimental release labeling does not excuse misrepresenting its guarantees.
