# Scalable Markdown: research and design directions

Research date: 9 November 2026. Prepared from the supplied Gemini conversation and an independent search of papers, specifications, project repositories, and implementation documentation.

This is a research memo and a proposed architecture. No SMD implementation or performance benchmark has been run. Project documentation establishes what a project claims or exposes; it does not independently validate its performance. The search establishes substantial related work, not an exhaustive novelty or patent assessment.

## The direction I would pursue

Build a Markdown-compatible document system with stable identities, versioned context, and safe mutations. Keep the human-facing document as ordinary UTF-8 `.md`. Use a companion engine for concurrency, history, retrieval, and dependency tracking. A binary snapshot may eventually accelerate the engine, but it should be an implementation detail until measurements justify standardizing it.

The most valuable product promise would be: **an agent can read a small, coherent slice of a workspace, make a change against that exact context, and receive either a validated commit or an explicit explanation of what became stale.**

That is more useful than a promise of faster Markdown parsing. It addresses the connection between what an agent knows and what it is allowed to change. The architecture below is my synthesis; the sources support its components, not the performance or novelty of the combination.

The first release should distinguish three compatibility levels:

| Level | Human experience | Guarantee |
| --- | --- | --- |
| Plain file | Open, edit, search, diff, copy, and render an ordinary `.md` file | Content remains portable; concurrent unmanaged saves have ordinary filesystem limitations |
| Managed workspace | Same files, with agents using a CLI, library, or MCP tools | Versioned reads, validated writes, durable operation history, and recoverable conflicts |
| Integrated editor | An optional adapter records the editor's base revision and applies remote edits to its buffer | Stronger live collaboration, cursor preservation, and reliable save rebasing |

Keeping Markdown syntax unchanged is achievable. Preserving every behavior of every unmodified editor while also guaranteeing that arbitrary stale whole-file saves never overwrite intent is not a credible unconditional promise.

## What to keep and correct from Gemini

Gemini's best suggestions are stable block addressing, selective context retrieval, expected-version checks, and separating editable content from collaboration machinery. Those are worth developing. Several other claims need correction before they become design requirements.

| Claim in the chat | Assessment | Consequence |
| --- | --- | --- |
| Agents must read an entire Markdown file | False as a format requirement. Tools can already return ranges, sections, or search results. | Compare SMD against a good indexed Markdown implementation, not only `cat` of a giant file. |
| Markdown parsing is the primary bottleneck | Unestablished for this workload. Existing parsers are designed for compact, efficient processing. | Profile parse time alongside model latency, token use, I/O, and contention. [MD4C](https://github.com/mity/md4c) |
| A CRDT resolves overlapping edits semantically | Too strong. Convergence does not establish coherent prose, valid code, or preserved domain constraints. | Define policies for overlap and validate the resulting state. [Peritext](https://www.inkandswitch.com/peritext/), [coordination avoidance](https://arxiv.org/abs/1402.2237) |
| Content hash and stable identity are interchangeable | They solve different problems: an edit changes a content hash; duplicate paragraphs can have identical hashes. | Give objects immutable IDs and separate revision hashes. |
| Caret anchors and metadata leave source UX unchanged | `^blk-01` is visible text in ordinary CommonMark. HTML comments still clutter source editing. | Put identity metadata in companion state by default; offer explicit inline anchors only as an option. |
| A binary file will behave natively in an ordinary text editor | It requires a projection or adapter. | Keep a real text representation and specify its consistency with engine state. |
| A sorted block table provides O(1) reads | Binary search is O(log B); a hash lookup may be expected O(1). Returning k bytes still costs at least proportional work. | State lookup, materialization, and end-to-end latency separately. |
| mmap eliminates allocations and latency | It can avoid particular copies; page faults, validation, output buffers, bindings, and serialization remain. | Measure the complete path instead of inferring a latency guarantee from a storage primitive. |
| Atomic append supplies a durable concurrent database | Reserving log space does not define completed records, recovery, flush ordering, or compaction. | Reuse a proven transactional substrate first. [SQLite atomic commit](https://www.sqlite.org/atomiccommit.html) |
| Shared memory works across a cluster with shared pointers | Ordinary shared memory is host-local; mappings can have different virtual addresses even on one host. | Use offsets or handles locally and a network protocol remotely. [Boost.Interprocess](https://www.boost.org/doc/libs/1_69_0/doc/html/interprocess/offset_ptr.html) |
| 50 ns reads, sub-ms operation latency, and 50k writes/s follow from this design | These are unsupported numbers in the conversation. | Treat speed as an experimental result, with workload and durability mode stated. |
| The combination is established as original | Not demonstrated. Relevant work already spans collaborative text, binary histories, agent memory, and Markdown knowledge formats. | Narrow the proposed contribution and test it against close prior art. |

The packed delta structure in the chat also leaves practical questions unanswered: a `u16` payload length limits a single payload to 65,535 bytes, `u32` offsets constrain addressable regions, and a Lamport timestamp alone does not describe a text CRDT's causal references or insertion semantics. A sketch like this is a starting illustration, not a file specification.

## The closest existing work

These projects materially change how I would position SMD.

| Work | What already exists | Useful opening for SMD |
| --- | --- | --- |
| [Open Knowledge Format v0.2](https://github.com/GoogleCloudPlatform/open-knowledge-format/blob/main/SPEC.md) | Markdown bundles with conventions for provenance, trust, lifecycle, and attested computations; runtime infrastructure is outside its stated scope. | Interoperate with the knowledge vocabulary while addressing concurrency and versioned context. It is a project specification, not proof of universal adoption. |
| [SQLite-Memory](https://github.com/sqliteai/sqlite-memory) | Markdown-aware ingestion, hybrid retrieval, embeddings, and offline-first agent-memory sync through SQLite tooling. | Investigate fine-grained edits and stale-read detection. Its README is not evidence that hundreds of agents can safely rewrite one Markdown paragraph. |
| [agent-doc](https://github.com/btakita/agent-doc) | Ordinary Markdown as a live agent session, editor integrations, diff-based turns, and Git history. | Study familiar editing workflows and integration behavior. The inspected README explicitly labels it alpha and single-user. |
| [Upwelling](https://www.inkandswitch.com/upwelling/) | A research prototype combining collaborative editing with drafts that can be merged as a group. | Group an agent's related changes into a proposal, without exposing intermediate output to every reader. |
| [Patchwork](https://www.inkandswitch.com/project/patchwork/) | Research into version control across writing and other media. | Workspace-scale history and branching are substantial prior art; study how those concepts can remain unobtrusive. |
| [Automerge](https://automerge.org/docs/reference/concepts/) | Structured collaborative documents, history, binary storage, and transport-independent sync. | Reuse or benchmark the machinery instead of assuming a custom format is necessary. |
| [Loro](https://www.loro.dev/docs/concepts/oplog_docstate) | Separate operation history and materialized state, snapshots, and collaborative data types. | An implementation candidate when offline collaboration is a real requirement. |
| [Yjs subdocuments](https://docs.yjs.dev/api/subdocuments) | Lazily loaded documents within a larger document structure. | A useful model for selective loading; provider support and cross-document transaction semantics still need investigation. |

My inference from this comparison: “Markdown plus CRDT plus vector search” is too broad to be a persuasive contribution. A stronger candidate is a precise, interoperable contract for **lossless source editing plus context-dependent transactions**, backed by evidence that it improves real agent workflows.

## Research worth reading, and what to borrow

### Concurrent text and structure

[Peritext, published at CSCW 2022](https://www.inkandswitch.com/peritext/), examines formatting and text-edit interactions. Borrow its discipline of defining intended behavior through difficult concurrent examples. It does not establish arbitrary Markdown block editing or program correctness.

[The Art of the Fugue](https://arxiv.org/abs/2305.00583) studies interleaving of concurrent insertions and introduces a stronger non-interleaving property. Borrow the test cases for two agents generating passages at the same insertion point. Keeping passages intact still does not reconcile contradictory claims.

[Eg-walker, EuroSys 2025](https://arxiv.org/html/2409.14252v1), is especially relevant to the performance question. It uses editing history and reconstructs transformation state where needed, rather than keeping all that state permanently materialized. Borrow the separation between history and the working representation. Its evaluation does not establish speed for SMD's proposed AST operations, indexes, or 100-agent workloads.

[A highly-available move operation for replicated trees](https://martin.kleppmann.com/2021/10/07/crdt-tree-move-operation.html) handles concurrent moves while preserving valid tree structure. Borrow a defined move operation instead of treating a move as unrelated delete and insert. [Loro's tree documentation](https://www.loro.dev/docs/tutorial/tree) connects this research to an implementation and describes sibling ordering with fractional indexes.

### Coordination and correctness

[Coordination Avoidance in Database Systems](https://arxiv.org/abs/1402.2237) asks which application invariants survive independent execution and merging. Borrow its central design question: which SMD operations actually need agreement? Independent note additions and publishing one authoritative decision have different requirements.

[Loro's own guidance on when not to use CRDTs](https://www.loro.dev/docs/concepts/when_not_crdt) explicitly separates merging from requirements such as exclusive ownership and globally enforced constraints. A hybrid architecture is consistent with the library's guidance.

[SQLite WAL](https://www.sqlite.org/wal.html) permits readers alongside a writer while retaining a single writer at a time. That is a credible v0 substrate for concurrent agent requests handled by an authority. It is not a distributed multi-writer database, and the WAL database should not be shared over a network filesystem.

### Context, retrieval, and agent interfaces

[SWE-agent, NeurIPS 2024](https://arxiv.org/abs/2405.15793), investigates how the agent's computer interface affects its effectiveness. Borrow the experimental focus on navigation, edit reliability, feedback, and recovery. A familiar human file format can coexist with a purpose-built agent API.

[RAPTOR, ICLR 2024](https://arxiv.org/html/2401.18059v1), builds retrieval trees with multiple levels of summarization. Borrow the idea of accessing different levels of detail. A summary hierarchy is a retrieval aid, not an authoritative replacement for source blocks; its published results are not evidence that SMD will improve software engineering.

[Filesystem-Based Memory for LLM Agents, July 2026 preprint](https://arxiv.org/html/2607.26637v1), is unusually close to this problem. In its studied settings, organization reduced retrieval cost on larger material without consistently improving answer quality; organization also degraded as stores grew for most tested managers. Borrow separate measurements for search economy, correctness, and maintenance health. This is not a concurrent file-editing benchmark.

[Towards a Science of Scaling Agent Systems, v3, April 2026](https://arxiv.org/html/2512.08296v3), evaluates architectures under controlled budgets and finds strong dependence on task structure. Borrow matched-budget comparisons and explicit measures of coordination overhead. Supporting many clients and improving task outcomes with more agents are separate claims.

[Why Do Multi-Agent LLM Systems Fail?, v3](https://arxiv.org/abs/2503.13657v3), supplies a taxonomy spanning design, alignment, and verification failures. Borrow it to classify mistakes that a storage engine cannot repair by itself. These agents and tasks do not establish the failure distribution of a future SMD system.

### Incremental documents and source preservation

The [CommonMark specification](https://spec.commonmark.org/0.31.2/) shows why Markdown sections cannot always be parsed independently: reference definitions can affect uses elsewhere, and block structure controls interpretation. A changed fence or container boundary can have a large invalidation region.

[Lezer Markdown](https://github.com/lezer-parser/markdown) demonstrates incremental parsing but documents a reference-link validation compromise. [tree-sitter-markdown](https://github.com/tree-sitter-grammars/tree-sitter-markdown) warns against relying on it where correctness is important. Borrow these parsers' incremental techniques where useful; require a conforming validation path for authoritative behavior. The Lezer repository points to a new canonical host, which returned HTTP 403 during this search; the linked mirror supplied the inspected documentation.

[Build Systems à la Carte](https://www.microsoft.com/en-us/research/wp-content/uploads/2018/03/build-systems-final.pdf) offers a useful connection beyond document editing: derived outputs have dependencies, and only affected outputs should need rebuilding. My proposed application is to summaries, embeddings, extracted claims, and code-linked documentation. This extension to agent knowledge is an architectural analogy, not a result established by the paper.

[W3C Web Annotation selectors](https://www.w3.org/TR/annotation-model/#text-quote-selector) combine exact text with surrounding context; its position-selector discussion explains the brittleness of offsets. Borrow quote-plus-context selectors for recovering anchors after ordinary file edits, with explicit ambiguity handling. This does not make identity recovery infallible.

### Synchronization and durable storage

[Yjs document updates](https://docs.yjs.dev/api/document-updates) describe binary updates, state vectors, and update composition. Borrow differential synchronization rather than retransmitting a whole document. Partial retrieval and partial replication must be designed separately.

[Automerge's storage model](https://automerge.org/docs/reference/under-the-hood/storage/) describes snapshots and incremental chunks that can be compacted without deleting changes the compactor never observed. Borrow that safety rule. [Automerge 3.0](https://automerge.org/blog/automerge-3/) also demonstrates that large implementation improvements can preserve an existing file format; the project's memory reduction claims are not transferable benchmark results for SMD.

[Braid-HTTP](https://datatracker.ietf.org/doc/draft-toomim-httpbis-braid-http/) is relevant to versioned patches and resumable subscriptions. As inspected, revision 05 is an individual Internet-Draft dated 2 November 2026, not an IETF-endorsed standard. Study its protocol vocabulary before inventing similar transport concepts.

[Keyhive](https://www.inkandswitch.com/project/keyhive/) explores access control for local-first data. Borrow the recognition that read/write permissions and revocation need their own model if SMD grows beyond a trusted local workspace. Convergence alone does not establish authorization.

## A proposed architecture that preserves Markdown

```mermaid
flowchart TD
    H[Human editing ordinary .md] --> I[File or editor adapter]
    A[Agents: CLI, library, or MCP] --> R[Versioned reads and transactions]
    I --> R
    R --> C[Validate read set, changes, and constraints]
    C --> S[Durable source revisions and operation journal]
    S --> M[Markdown file projection]
    M --> H
    S --> X[Block index and dependency graph]
    X --> R
    S --> D[Derived views: search, summaries, embeddings]
    D --> R
    S -. optional replication .-> P[Other workspace replicas]
```

These are logical components. A first implementation can place them in one process and one SQLite database rather than deploying a fleet of services.

### 1. Preserve source bytes and derive structure

Keep raw text as the content representation. Derive a source-mapped structural index over it. Preserve blank lines, indentation, comments, fence spelling, reference definitions, line endings, and unknown extensions. A normalized AST alone discards distinctions people expect a text editor and Git to retain.

An unchanged file should survive import/export byte-for-byte. A small managed edit should modify only its intended source ranges, except where an explicitly requested structural operation requires wider changes. Interpretations and summaries are derived views.

Start with a pinned Markdown profile and a conforming parser. Full parsing can be a useful correctness baseline. Add incremental maintenance when profiling shows it matters, with a full-parse fallback for broad invalidations. An optimization must not silently change the Markdown dialect.

### 2. Keep object identity, revision, and location separate

Each addressable object has an immutable random ID, an evolving revision token, and a source range within a particular document revision. A content digest can support caching and exact content checks, but it is not the object's identity. Parent membership and sibling position have revisions too.

Renaming a heading should preserve identity. Duplicating a paragraph should create a new identity. A split should retain explicit lineage to its source object; a merge should record which identities were combined. Do not allow old handles to silently target an unrelated replacement.

For unmanaged edits, attempt identity recovery using the previous source map, structural context, quote selectors, neighboring IDs, and exact-text matches. When repeated content makes the correspondence ambiguous, return an unresolved identity mapping. Guessing an anchor is especially dangerous when the next operation writes through it.

### 3. Offer coherent reads, then validate dependencies

An agent's read result should contain the selected text, object IDs, revisions, document or workspace snapshot, structural context, and any explicit omissions. Additional reads should be pin-able to the same snapshot.

Record the objects and derived views returned to that agent. A proposed transaction validates both the write targets and its declared or automatically captured read dependencies. This detects a change made using an obsolete premise even when the target paragraph itself was untouched.

Example: an agent reads “the API timeout is 30 seconds” and writes a runbook paragraph. Another agent changes the timeout to 5 seconds before the runbook commits. A write-target hash alone misses this. Checking the timeout dependency catches it.

An observation log proves which information tools returned, not everything an agent mentally relied on. Reads outside the engine, external sources, omissions, and missing dependencies remain limitations. For an uncertain read set, validate a broader snapshot or require explicit preconditions. Query predicates also need validation when newly inserted matching material could change a result.

### 4. Choose conflict behavior per operation

| Operation | Proposed default |
| --- | --- |
| Insert independent notes under a shared parent | Accept with explicit ordering rules; validate parent and insertion context |
| Edit two independent blocks | Commit if relevant dependencies still match |
| Replace the same paragraph twice | Keep the competing proposal and report overlap; do not silently choose a winner |
| Concurrently edit the same code block | Keep proposals separate until a validated merge is available |
| Move a subtree | Validate structural preconditions; use a defined tree algorithm if replicated |
| Claim a task or publish a decision | Use authoritative compare-and-set or another coordinated protocol |
| Co-edit prose offline | Optionally use a proven text/rich-text replication engine within a draft |

The system should preserve every durably acknowledged proposal. That does not mean accepting every proposal into the current document. Distinguish accepted, pending, rejected, and superseded changes in the journal.

### 5. Start with an authoritative local commit path

For v0, a local daemon can accept concurrent requests and serialize short validated commits. Agents spend most of their working time outside that commit path. A hundred connected agents do not imply a hundred storage writes at the exact same instant.

Use database transactions, idempotency keys, snapshots, and a durable record of each accepted operation. State whether an acknowledgment means persisted to stable storage or only accepted in memory. Benchmark the chosen durability setting.

Only add independent multi-machine writing when offline or disconnected work is a real requirement. Replicating draft operations and accepting an authoritative published state are different protocols. A transaction validated on one isolated replica is not thereby globally validated.

### 6. Define file projection and recovery explicitly

One possible layout is:

```text
docs/
  architecture.md
  runbook.md
.smd/
  state.sqlite         # durable revisions, IDs, proposals, journal, projection records
                       # also holds rebuildable index tables in v0
```

In a managed session, the transaction journal and committed source revisions define accepted state. The `.md` files are editable materializations of it. Files remain usable without the engine; the engine reconciles changes when it resumes.

The database is **not entirely a disposable cache**. Search tables can be rebuilt; proposal history, identity lineage, and provenance cannot necessarily be reconstructed from the current `.md` files. Backup/export must preserve durable metadata. Git can continue to version content, but merging a binary database through Git is not a collaboration protocol. Provide a portable metadata export or workspace bundle when clones must preserve identities and history.

Commit engine state and projection intent together, then write the projection and record its digest and revision. Recovery can retry projection after a crash. A database transaction does not make replacement of several external text files atomic; plain filesystem readers may temporarily see different projection revisions. Snapshot API readers can receive a coherent workspace view.

Before projecting, detect unexpected disk changes and import them as proposed edits. A watcher alone cannot close every race with an arbitrary unmodified writer. With a known editor base revision, perform a three-way rebase. Without it, preserve the observed file and flag ambiguous overlap. Stronger save guarantees require an editor adapter or managed write path.

## Ideas I would prioritize

These ideas combine existing techniques. Their value and novelty need experiments and a narrower prior-art review.

| Idea | What the agent gains | First experiment |
| --- | --- | --- |
| **Context-dependent transactions** | A change fails explicitly when the facts used to make it have changed | Concurrently change a requirement while another agent updates the implementation plan |
| **Lossless structural addressing** | Small, reliable edits without source reformatting | Import/export a Markdown corpus, then patch one paragraph and inspect all unrelated bytes |
| **Dependency-aware freshness** | A summary or recommendation carries the source versions it describes | Edit one dependency and check which derived artifacts become stale |
| **Task-sized proposals** | One coherent agent change can be accepted, inspected, or reverted together | Rename a concept across linked sections and inject an overlapping edit |
| **Version-pinned context bundles** | Bounded context with enough surrounding constraints to act | Compare whole-file reads, good section reads, and bundled context at equal task budgets |
| **Selective subscriptions** | Agents learn about relevant changes without receiving every edit | Measure delivered bytes and irrelevant events under 100 simulated readers |
| **File-compatible identity recovery** | Ordinary edits do not routinely break agent handles | Rename, reorder, duplicate, split, and merge blocks through a text editor |

A particularly useful connection is to build systems. Treat a document's derived summary, extracted requirement list, or embedding as an output built from versioned inputs. Record input hashes plus generator/model/prompt/configuration versions. On a relevant input change, mark the result stale and recompute on demand or in a coalesced background job.

Freshness here means “the recorded dependencies match,” not “the claim is true.” A dependency graph can be incomplete. Generated prose can omit a condition or introduce an error. Keep source evidence accessible and distinguish an asserted dependency from one inferred by a model.

For software engineering, a block could depend on a Git commit and a code symbol. A passing test result should record the exact code revision, test selection, environment, and outcome it verified. A later code edit invalidates its applicability. For knowledge work, a claim could carry source versions, contradictory evidence, and a supersession link. Both domains benefit from versioned evidence, even though their validators differ.

## How to make performance claims credible

Define separate sizes: total source bytes N, block count B, returned bytes k, retained history H, agents A, request rate, and the fraction of writes aimed at the same objects. These dimensions stress different parts of the system.

| Path | Plausible behavior to aim for | Caveat |
| --- | --- | --- |
| Cold import | Scan and parse the supplied source | Cannot discover arbitrary unindexed structure without inspecting it |
| Indexed block read | O(log B + k), or expected O(1 + k) with an appropriate hash index | Storage misses, authorization, and transport still cost time |
| Small text mutation | Work related to changed bytes, index updates, and affected parsing | A Markdown delimiter change may affect much more of the document |
| Whole-file export | At least O(N) output work | Lazy section reads avoid whole-file export; they do not make it free |
| Historical query or merge | Depends on snapshot strategy and relevant history | Compaction and old replicas impose retention tradeoffs |
| Search and summaries | Measured independently from commit latency | Embedding/model work should not block the durable edit path |

Store the original text bytes directly where possible. Maintain indexes and snapshots so agents avoid unnecessary scans. Coalesce file projections and background index updates during bursts, while reporting which revision each read sees. Use bounded logs and explicit backpressure rather than an overwrite-on-wrap buffer for acknowledged operations.

SIMD, mmap, custom page layouts, and shared-memory transport are possible later optimizations. They should answer measured bottlenecks. They do not establish correctness, and a binary representation does not by itself reduce the text tokens sent to a language model.

The fair comparisons include plain Markdown with range/search tools, an indexed Markdown service, the same transactional design with and without a CRDT, and relevant current CRDT implementations. Pin exact library versions, corpora, hardware, durability mode, and output sizes. Report cold and warm behavior, p50/p95/p99 latency, memory, bytes written, retry rates, and task outcomes.

## What I would build first

Build a local library and CLI with `outline`, snapshot `read`, `changes`, `propose`, and `commit`. Add a thin MCP adapter if it helps agent adoption. Implement exact-source storage, block IDs, optimistic transactions, and durable recovery before introducing offline replication.

Use a conforming Markdown parser for the baseline, a transactional database, and an explicit save-reconciliation policy. Keep semantic search optional. Do not make agents learn a new markup syntax to use the system.

The decisive demo is not a nanosecond lookup. It is a familiar `.md` file that humans can edit while many agents work against small snapshots, with no silently discarded acknowledged changes, visible overlap handling, bounded context, and reliable recovery. Then show whether those properties reduce retries, context use, and task failures compared with well-engineered Markdown tooling.

The companion [prototype brief](PROTOTYPE_BRIEF.md) turns this direction into concrete acceptance criteria and experiments.
