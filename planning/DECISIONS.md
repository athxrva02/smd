# SMD architecture decision register

Date: 9 November 2026. These are explicit design decisions for the first implementation, not measured findings.

| ID | Decision | Reason | Revisit when |
| --- | --- | --- | --- |
| A01 | Real `.md` source and companion state | Preserves ordinary editors/renderers/Git | User explicitly chooses a container/editor-only product |
| A02 | Exact bytes authoritative; structure derived | Avoids printer-induced churn and unknown-syntax loss | Never without a new compatibility profile |
| A03 | Rust native core | Ownership, embedding, bounded data structures | Whole-path profiling shows boundary costs outweigh benefits |
| A04 | Immutable persistent memory state | Coherent fast reads, shared snapshots, SQL-free resident lookups | Measured memory/reclamation costs justify another approach |
| A05 | SQLite durable backend first | Proven transaction/recovery substrate and a strong baseline | B3 custom-store gate passes |
| A06 | One authority per workspace | Explicit total order and atomic multi-document acceptance | Real workload saturates authority; distributed specification is funded |
| A07 | Optimistic context validation | Detects stale premises and overlapping writes | Can only be narrowed with sound predicate equivalence tests |
| A08 | No automatic overlapping paragraph/code merge | Convergence cannot establish semantic correctness | User selects a separate draft collaboration policy |
| A09 | Full parse oracle before incremental parsing | Markdown context can invalidate distant structure | Incremental algorithm proves equivalent on conformance/differential campaigns |
| A10 | IDs separate from positions/hashes | Preserves identity through edits and avoids duplicate-text ambiguity | Core identity contract remains invariant |
| A11 | Default durable acknowledgment | Comparable safety expectations and honest benchmarks | We add an explicitly weaker, separately named profile |
| A12 | Asynchronous, observable file projection | Avoids full-file I/O on every commit-critical path | Integration provides a better measured visibility mechanism |
| A13 | Base-aware editor integration optional | Raw file watchers cannot recover unknown editor base intent | Editor integration becomes the primary supported workflow |
| A14 | Lexical/structural reads before embeddings | Source operations stay useful offline without model cost | Retrieval evaluation demonstrates a material gap |
| A15 | Bounded queues/context leases/history | Controls overload and memory/recovery debt | Tested envelope and quotas are deliberately expanded |
| A16 | No public binary `.smd` layout frozen in v0.1 | Avoids standardizing premature optimization | Cross-implementation need and B3 evidence justify it |

## Research foundations and implementation checks

The earlier [research memo](../RESEARCH.md) contains prior art and the limits of its applicability. Specific implementation references verified for this plan:

- [pulldown-cmark parser and offset iteration](https://docs.rs/pulldown-cmark/latest/pulldown_cmark/struct.Parser.html): production parser candidate; offset coverage and dialect correctness still need SMD fixtures.
- [ArcSwap](https://docs.rs/arc-swap/latest/arc_swap/): atomically replaceable shared roots; SMD must still define publication/durability/lifetime semantics.
- [imbl](https://docs.rs/imbl/latest/imbl/): persistent collection candidate; measure actual document/snapshot allocations.
- [rusqlite](https://docs.rs/rusqlite/latest/rusqlite/): SQLite binding candidate; lock a bundled patched native library and verify startup configuration.
- [SQLite WAL](https://www.sqlite.org/wal.html): single-writer/read concurrency and patched WAL-reset requirement.
- [SQLite synchronization pragmas](https://www.sqlite.org/pragma.html#pragma_synchronous): explicit durable/platform settings.
- [SQLite online backup](https://www.sqlite.org/backup.html): consistent backup mechanism.

Documentation was inspected to verify candidate capabilities. Exact version compatibility, dependency advisories, and the final lockfile are W00 work; no untested version combination is declared supported here.

## Known technical risks and their resolution gates

| Risk | Mitigation | Evidence needed |
| --- | --- | --- |
| Offset events omit source trivia/reference syntax | Lossless coverage adapter over original bytes | W02 corpus and no-op exactness |
| Insertion shifts all downstream block positions | Lazy interval offsets and persistent indexes | W03 complexity/allocation traces |
| Same-document writes repeatedly invalidate preparation | Narrow semantic predicates, bounded reprepare, scheduling | P-single retries and useful throughput |
| Long snapshots retain large shared state | Leases, unique-memory accounting, lazy load, admission | Saturation/soak and expiry tests |
| Full parsing defeats large-document edit targets | Profile then safe incremental parsing/fallback | P-large plus differential campaign |
| File projection dominates bytes written | Coalesce, stream, explicit flush/lag, editor integration | Projection write amplification and latency |
| Metadata/journal grows indefinitely | Explicit retention/checkpoints/GC with preserved identity | Million-operation disk/recovery tests |
| Database commits but memory publication fails | Stop latest admission, recover accepted root, retry original ticket | Publication crash fixtures |
| Watcher incorrectly assumes knowledge of editor base | Preserve observations; block ambiguous overwrite | Stale/racing save interop fixtures |
| Hash/tree shape confused with source identity | Separate root, raw source digest, object ID and revision | Round-trip/dedup/reverted-content tests |
| Conservative query guards cause false conflicts | Start sound; measure before refining scope | Search phantom and false-rejection evaluation |
| Multi-host scope creeps into local guarantees | Separate protocol profiles and decision gates | New distributed consistency spec before rollout |

## Change procedure

To change an accepted decision, record triggering evidence, affected guarantee/API/store versions, migration/compatibility consequences, replacement design, and a fixture that distinguishes old/new behavior. Performance-only changes preserve normative outcomes. Semantic changes require an explicit protocol/spec revision. A failed performance target never authorizes silent data-loss or weaker durability.
