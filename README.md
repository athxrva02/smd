# SMD — Scalable Markdown

SMD preserves ordinary Markdown while providing versioned partial reads, stable block identities, context-dependent transactions, and durable history for agents and humans.

**Status:** specification draft 0.1, 9 November 2026. No engine has been implemented and no performance target has been measured. The documents below are the proposed contract for implementation; measured release gates determine readiness.

| Document | Purpose |
| --- | --- |
| [Core specification](spec/SMD-0.1.md) | Normative content, identity, consistency, mutation, and compatibility rules |
| [Protocol](spec/PROTOCOL.md) | Library/CLI/RPC behavior, contexts, receipts, operations, errors, and examples |
| [Storage and recovery](spec/STORAGE.md) | Durable state, memory layout, commit sequencing, projection, backup, and migrations |
| [Implementation plan](planning/IMPLEMENTATION.md) | Crates, interfaces, ordered work packages, dependencies, and completion criteria |
| [Evaluation and release gates](planning/VALIDATION.md) | Correctness, fault injection, benchmarks, real-agent evaluation, and release evidence |
| [Architecture decisions](planning/DECISIONS.md) | Chosen tradeoffs, alternatives, and evidence required to revisit them |
| [Commit request schema](spec/schemas/commit.schema.json) | Machine-readable wire contract for committing a retained proposal |
| [Mutation proposal schema](spec/schemas/proposal.schema.json) | Machine-readable v0.1 operation and precondition contract |
| [Research memo](RESEARCH.md) | Prior art and rationale |
| [Original prototype brief](PROTOTYPE_BRIEF.md) | Earlier exploratory brief; the specification and plan now take precedence |

## Design commitment

Humans edit real UTF-8 `.md` files. Agents use the same text through a small library, CLI, or MCP adapter. The running authority validates changes against the context used to create them. Immutable memory snapshots serve warm reads; a single local durable commit path establishes accepted state.

The first release targets one authority per workspace, concurrent clients, multi-document transactions, Linux and macOS, and reproducible benchmarks. Independent offline replicas and multi-authority distributed writes are later profiles, with separate consistency specifications. An ordinary unmodified editor retains ordinary save behavior; stronger collaboration uses an adapter that supplies its base revision.

## Reading order

Read the core specification, protocol, storage design, implementation plan, then validation plan. Begin coding with work packages W00–W02. Do not start a custom journal, CRDT, or binary file format until its decision gate is met.

## Specification precedence

Core normative guarantees take precedence over protocol details; protocol takes precedence over implementation examples. Storage design is binding for the reference implementation, but a conforming backend may use another layout if it preserves the core contract and passes the same tests. The implementation plan cannot weaken a guarantee to meet a benchmark. Any inconsistency must be resolved in these documents and a regression fixture before implementation proceeds in the affected area.
