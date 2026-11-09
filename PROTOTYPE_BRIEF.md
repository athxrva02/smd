# SMD v0: prototype and evaluation brief

Date: 9 November 2026. This is a proposed experiment, not an implemented system or a performance result. See [the research memo](RESEARCH.md) for sources and reasoning.

## Hypothesis

Ordinary Markdown can support safer, cheaper multi-agent work when the runtime provides lossless structural addressing, coherent partial reads, and transactions that validate the context used to make a change.

Test the runtime contract before designing a new binary file format. Preserve `.md` syntax and normal human editing. Limit the first strong concurrency guarantee to managed writes; characterize unmanaged editor behavior separately.

## Smallest useful implementation

Use one local process and one transactional database. Store source revisions, stable block IDs, proposals, operation records, and projection records. Put rebuildable indexes in separate tables so their lifecycle is explicit. Expose a library and CLI; an MCP adapter can call the same implementation.

The first parser may fully reparse a document after a change. That supplies a correctness baseline and makes the cost visible. An incremental index becomes a separate optimization with differential checks against the baseline.

Implement these operations:

| Operation | Required behavior |
| --- | --- |
| `outline(path)` | Return addressable objects, structural context, revisions, and source sizes |
| `read(snapshot, targets, budget)` | Return source and dependencies from one coherent snapshot; report omissions |
| `changes(cursor, scope)` | Return relevant changes or explicitly require resynchronization if the cursor expired |
| `propose(snapshot, operations, reads)` | Retain a task-sized candidate edit without publishing incomplete work |
| `commit(proposal, idempotency_key)` | Validate preconditions and constraints atomically, or return a typed conflict |
| `export(snapshot)` | Materialize ordinary Markdown; preserve exact bytes for unchanged content |
| `reconcile(path, known_base?)` | Import external edits; preserve ambiguous versions instead of guessing |

The engine supplies revisions and IDs. Agents copy returned tokens; they should not calculate hashes, line offsets, or causal clocks themselves.

An illustrative transaction could look like this. Tokens are opaque examples, not a finalized wire schema:

```json
{
  "proposal_id": "proposal-runbook-timeout",
  "base_snapshot": "snapshot-42",
  "idempotency_key": "request-7",
  "reads": [
    {"id": "requirement-timeout", "revision": "revision-11"},
    {"id": "runbook-paragraph", "revision": "revision-4"}
  ],
  "operations": [
    {
      "type": "replace_block",
      "target": "runbook-paragraph",
      "expected_revision": "revision-4",
      "markdown": "Allow up to 30 seconds for the request to complete."
    }
  ]
}
```

If the timeout requirement changes while the paragraph remains unchanged, return `STALE_READ` with the changed dependency. If the paragraph changes, return `WRITE_CONFLICT`. If the target's identity cannot be resolved safely after a split or external rewrite, return `AMBIGUOUS_TARGET`. Retransmission with the same idempotency key returns the original result; reusing a key with different content returns an error.

Register dependencies for all engine reads in the task session, then let the client explicitly include or conservatively retain them. An agent that uses shell reads outside the engine has bypassed that observation mechanism. The implementation must not claim complete read-set validation in that case.

## Commit protocol

1. Capture the request and establish its idempotency identity.
2. Open a database write transaction and read the current accepted versions.
3. Validate write targets, read dependencies, structure, and declared constraints.
4. Apply the proposed source edits to a candidate state and parse/validate that state.
5. Persist accepted source, operation record, dependency invalidations, and projection intent together.
6. Commit using the configured durability policy; acknowledge precisely that level of durability.
7. Project the new text to disk and publish versioned events. Retry unfinished projection after a crash.

A later optimization may prepare expensive candidate parsing outside the commit transaction, then revalidate its inputs before committing. This reduces the time other writers wait without accepting a result prepared against obsolete inputs.

The external `.md` files and database are not one atomic filesystem transaction. A successful API commit can precede completion of its file projection. Report `committed_revision` and `projected_revision` separately. A `flush` operation can wait for projection. Ordinary file readers do not receive workspace snapshot isolation across multiple files.

An arbitrary editor can write between a disk check and a projection. A watcher does not prevent this. Keep the live-collaboration guarantee scoped to coordinated writers and editor adapters; use external-save reconciliation with preserved alternatives for uncoordinated writes.

## Core invariants

| Invariant | Acceptance criterion |
| --- | --- |
| Lossless import/export | No-op round trip reproduces every source byte in the declared input corpus |
| No unrelated source churn | A managed local edit leaves unrelated source bytes unchanged unless the operation explicitly changes structure |
| Stable identity | Managed rename/move preserves identity; copy receives a new ID; split/merge records lineage |
| No silent stale replacement | A stale write token cannot overwrite a newer target through a managed commit |
| Dependency validation | A changed declared read dependency prevents commit until the client rebases or revises its proposal |
| Atomic managed transaction | All accepted changes in a transaction appear together to snapshot API readers |
| Durable acknowledgment | Fault injection does not lose operations acknowledged under the tested durable mode |
| Idempotent request | Retrying an identical commit produces one accepted operation |
| Explicit ambiguity | Duplicate text and uncertain external saves do not silently redirect a write |
| Recoverable projection | Restart detects and completes or reconciles a partially projected accepted revision |

Parser validity alone cannot prove semantic correctness: Markdown is permissive, and valid Markdown can contain broken code or contradictory instructions. Domain validators need explicit scope and revision-bound results.

## Workload matrix

Use simulated clients for storage/concurrency tests, then a smaller number of real agents for task outcomes. Keep those results distinct.

| Dimension | Proposed values |
| --- | --- |
| Agents/clients | 1, 10, 100, 500 |
| Document sizes | 10 KB, 1 MB, 100 MB |
| Workspace sizes | One document; 1,000 files; 100,000 small files |
| Mutation sizes | One character; one paragraph; one code block; multi-section replacement |
| Contention | Independent blocks; 10% of blocks receive most writes; one shared block |
| History | Fresh import; 100,000 operations; 1,000,000 operations |
| Read/write mix | Read-heavy; balanced; write burst with idle intervals |
| Cache state | Cold start; warm indexes; index rebuild |
| Durability | Each supported mode measured and labeled separately |

This is a coverage menu, not a requirement to run the full Cartesian product. Begin with typical documents and the highest-risk scenarios, then expand where results reveal a limit. Offer an explicit request rate and saturation sweep; client count alone does not define load.

## Adversarial scenarios

1. One hundred clients replace independent blocks from the same starting snapshot. Validate dependencies narrowly enough that independent writes can succeed.
2. One hundred clients replace one paragraph. Preserve all submitted proposals and surface conflict outcomes; do not count rejected writes as successful collaborative edits.
3. Two clients insert long passages at the same position. Check the specified ordering and whether passages stay intact.
4. Move a section while another client edits a descendant. Verify identity, containment, and the selected conflict policy.
5. Delete a block while another client edits it. Confirm the proposal is retained with an explicit outcome.
6. Split a paragraph while another client holds its old handle. Verify lineage and stale-target behavior.
7. Duplicate identical paragraphs, then externally reorder them. Confirm that uncertain identity recovery cannot target a write silently.
8. Remove a closing code fence or change a list/container boundary. Compare the index and rendered interpretation with the full-parser baseline.
9. Change a reference definition used elsewhere. Verify semantic invalidation even if distant source text is unchanged.
10. Save a stale editor buffer after an agent commit, with and without a known editor base. Preserve observed alternatives and classify what can actually be recovered.
11. Deliver a commit response late, then retry the same request. Verify exactly one accepted journal entry.
12. Terminate the process between acceptance, database commit, file replacement, and projection recording. Verify documented recovery at each boundary.
13. Fill the disk during commit or projection. Verify acknowledgment and recovery semantics.
14. Rebuild derived indexes while edits continue. Readers must see a defined revision or an explicit unavailable/stale result.
15. Change a source block while a summary is being generated. Do not publish the summary as current against the newer source revision.
16. Evict subscription history, then reconnect an old cursor. Require a snapshot resynchronization rather than silently skipping events.

If replication is later introduced, add partitions, reordered/duplicated delivery, concurrent tree moves, old-client reconnection after compaction, and authorization changes. Do not infer distributed correctness from local transaction tests.

## Baselines

Compare against useful existing approaches, not deliberately unsafe file writes alone:

| Baseline | Why it matters |
| --- | --- |
| Plain Markdown with search, ranges, and correct file-write coordination | Separates new benefits from tools Markdown can already support |
| Indexed Markdown plus optimistic transactions, without CRDT | Tests whether an authority already solves the target workload |
| SMD with full parsing | Provides a correctness and simplicity baseline |
| SMD with incremental parsing/index maintenance | Measures the optimization without changing mutation semantics |
| A current Loro, Automerge, or Yjs implementation, when offline sync is evaluated | Compares a custom design with actual collaboration engines |

Pin versions and include maintenance costs. Different conflict policies or durability modes are different workloads; do not hide those differences behind a single throughput chart.

## Metrics and provisional gates

Report p50/p95/p99 latency for reads, accepted durable commits, rejected commits, and projection completion. Also report memory, startup time, recovery time, log/index size, bytes written, CPU time, pending queue size, conflict rate, retries per successful task, and total bytes/tokens delivered.

Suggested engineering targets, to revise after baseline measurements:

| Target | Qualification |
| --- | --- |
| Zero observed violations of the listed safety invariants | In the published corpus and fault-injection runs; this is not a proof of universal correctness |
| Warm 4 KB block reads below 5 ms p95 | Same-host API, with hardware and load specified; exclude model inference, include interface overhead |
| Durable 1 KB non-overlapping edits below 25 ms p95 at 100 clients | State offered request rate, flush policy, queue utilization, and accepted-write rate |
| Most read work follows selected content size | Increase unrelated document/workspace size and report the resulting latency slope |
| Small-file workflow remains practical | Publish the measured overhead against ordinary Markdown; do not claim it is literally free |
| Lower context use without lower task quality | Compare matched tasks and budgets, including a strong indexed-Markdown baseline |

The numerical targets are proposed product goals, not claims supported by the research. The important decision is whether measured benefit justifies the additional engine and metadata.

## Real-agent evaluation

Use at least two task families. Software tasks should connect requirements, code changes, runbooks, and revision-bound test evidence. Knowledge tasks should integrate sources, update claims when evidence changes, and maintain summaries without losing qualifications.

Keep model, prompts, task budget, and validators controlled. Compare one agent and a modest team as well as a storage-only 100-client simulation. Record success, critical mistakes, human intervention, tokens, elapsed time, overlap handling, and stale-context failures. Classify storage failures separately from reasoning failures.

An ablation should remove read-dependency validation while keeping block writes and retrieval identical. Another should compare structural retrieval with and without generated summaries. These isolate whether the proposed contributions actually help.

## Decisions after the prototype

Adopt a CRDT if disconnected independent editing provides enough value to justify its semantics and storage costs. Adopt a custom binary snapshot if profiles identify loading or representation costs that existing substrates cannot meet. Adopt shared-memory IPC if serialization/transport dominates the observed workload. Add embeddings if exact/lexical/structural retrieval leaves an important measured gap.

Standardize the externally visible guarantees and operation semantics before freezing internal bytes. A useful initial deliverable is a conformance corpus plus a small implementation that other tools can call while users continue editing Markdown.
