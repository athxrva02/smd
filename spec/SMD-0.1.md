# SMD core specification 0.1

Status: implementable draft, 9 November 2026. Keywords MUST, MUST NOT, SHOULD, and MAY express requirement strength. All performance numbers are release targets, not established properties of an existing implementation.

## 1. Scope and profiles

SMD is a document and mutation protocol with portable Markdown content. It does not require a new source extension. `.md` is the default human-facing representation. Companion state contains identity, history, proposals, and indexes.

| Profile | Required behavior |
| --- | --- |
| `smd-local/0.1` | One authority on one host, durable commits, immutable snapshots, concurrent clients, managed multi-document transactions, file reconciliation |
| `smd-editor/0.1` | Local profile plus base-aware save proposals and notifications suitable for editor buffer integration |
| Future remote profile | Authenticated access to the same authority; no independent remote authority implied |
| Future replicated profile | Independently writable replicas; requires separate causal, merge, authorization, and publication semantics |

The release MUST NOT claim distributed multi-writer consistency based on local-profile results. Scalability means a measured capacity envelope with backpressure, not unlimited clients or conflict-free acceptance of incompatible edits.

## 2. Required guarantees

| ID | Guarantee |
| --- | --- |
| G01 | Unmodified import/export preserves exact supported source bytes. |
| G02 | A managed edit changes only declared source ranges and explicitly allowed structural effects. |
| G03 | Live object identities never silently retarget unrelated objects. |
| G04 | Reads within a context use one accepted workspace snapshot. |
| G05 | Every accepted mutation validates mandatory write preconditions and all recorded read dependencies. |
| G06 | Managed commits form a single total order, and their changes publish atomically to API readers across documents. |
| G07 | A successful durable acknowledgment survives tested process/OS/storage faults within the declared storage assumptions. |
| G08 | Retried commit requests are idempotent for the documented retention period. |
| G09 | A proposal explicitly acknowledged as retained is recoverable until its documented deletion/retention deadline. |
| G10 | Overload, expired history, ambiguity, projection failure, and stale indexes are explicit states. |
| G11 | The ordinary file representation stays readable without the engine. |
| G12 | Unknown or unimplemented mandatory operations/capabilities fail before mutation. |

These guarantees apply to managed operations. Raw filesystem readers have no multi-file snapshot isolation. Unobserved editor buffers and writes outside the engine cannot acquire guarantees by being discovered later by a watcher.

## 3. Content model

### 3.1 Bytes and dialect

Managed content MUST be valid UTF-8. Preserve BOM, CRLF/LF/mixed line endings, trailing whitespace, empty files, final-newline presence, comments, and spelling of delimiters. Invalid UTF-8 files MUST be left untouched and reported `UNSUPPORTED_ENCODING`; an explicit later transcoding tool is outside v0.1.

The default interpretation is `commonmark-0.31.2`. Optional `smd-gfm/0.1` enables exactly tables, strikethrough, task lists, and GFM autolinks when independently validated; it MUST be advertised separately. Frontmatter and wiki/MDX/Obsidian syntax MUST be preserved as bytes; v0.1 does not promise their semantics. Dialect changes require a document-wide precondition, rebuild, and invalidation.

CommonMark validity alone does not establish useful structure: arbitrary text can be valid Markdown. Postconditions therefore constrain the intended edit shape, and optional external validators establish domain-specific properties.

### 3.2 Two views

The exact source sequence is authoritative content. A parsed block tree and a derived outline are views over a particular source revision. They MUST NOT be serialized back through a normalizing Markdown printer to implement unrelated edits.

The block tree contains document, paragraph, heading, code block, list, list item, quote, HTML block, thematic break, table where supported, reference definition, and opaque/trivia spans needed for exact coverage. Inline nodes are lazily derived and are not stable mutation targets in v0.1.

The outline is separate: an eligible document-level heading owns a range through the next eligible heading of equal or lower level. Headings within quotes/lists remain block-tree nodes and do not define document-level outline sections. A section range includes its heading and interior trivia. The preamble is an explicit range before the first eligible heading. Skipped heading levels create no synthetic source bytes.

Block ranges MAY nest; siblings' owned ranges MUST NOT overlap. Trivia ownership MUST be deterministic: non-content bytes between siblings belong to a separate gap record, not implicitly to both blocks. Raw block text excludes adjacent gap records. Section text includes gaps contained in its range. The parser adapter MUST publish test vectors for boundary cases.

### 3.3 Coordinates

Wire source ranges use zero-based UTF-8 byte offsets `[start,end)` at an explicit document revision. Both endpoints MUST be valid UTF-8 boundaries. No Unicode normalization is implicit. CRLF is preserved; edit APIs MAY replace an entire CRLF pair but MUST NOT split it. Line/column display coordinates are supplementary; line is one-based and column is a zero-based UTF-8 byte count excluding line-ending bytes. Editor adapters MUST convert UTF-16 or code-point coordinates explicitly.

Absolute offsets are revision-specific, never object identity. A source-splice operation always supplies an exact document revision.

## 4. Identity and revision model

Workspace, document, block, proposal, transaction, and context IDs are UUIDv4 strings with type prefixes: `ws_`, `doc_`, `blk_`, `prop_`, `tx_`, `ctx_`. IDs MUST be generated by the engine using an OS random source. IDs are not secrets. IDs imported from a verified bundle retain their values unless importing into a colliding workspace requires an explicit remap report.

A workspace has an immutable epoch UUID and a monotonically increasing signed-64-bit commit sequence. Numeric revision counters MUST be encoded as decimal strings on the wire. A revision is opaque to clients and has form `r:<epoch>:<sequence>`; sequence zero is bootstrap. A reset or incompatible restoration MUST create a new epoch. Plain restart MUST preserve it.

Distinct revision keys track distinct observations:

| Key | Changes when |
| --- | --- |
| `document.source` | Any source byte changes |
| `document.path` | The managed path changes |
| `document.references` | Normalized reference-definition meaning/order or dialect changes |
| `block.source` | Its source bytes or interpreted block kind changes |
| `block.placement` | Its parent or adjacent-gap/relative placement changes |
| `section.content` | Any source inside its range or its boundaries changes |
| `scope.membership` | Members/order in a selected collection change |
| `scope.content` | Any accepted source/dialect content inside that scope changes |
| `workspace.catalog` | Document creation/deletion/rename or searchable membership changes |
| `derived.artifact` | Published derived content, generator, or dependencies change |

Revision tokens MUST advance when a value changes and MUST NOT revert when content returns to an earlier value. A content digest is separate, used for integrity/deduplication. Deletion produces a tombstone; ID reuse is prohibited. A byte-identical no-op MUST return `NO_CHANGE` without advancing content revisions or sequence.

Managed replace preserving one block kind retains its ID. `replace_block` that changes kind is rejected; use section/source editing with explicit shape postconditions. `move_section` retains unambiguously corresponding descendant IDs. A copy receives new IDs. On split/merge, the old IDs tombstone and newly generated IDs record predecessor lineage. A client MAY request a documented one-to-one successor; ambiguous lineage MUST NOT redirect a write.

Reparse matching uses known edit provenance and exact transformed spans first, not a fuzzy content-only guess. Untouched nodes preserve IDs only when kind and transformed range remain provably equivalent. External ambiguous correspondence yields new IDs and an ambiguity report; old IDs remain tombstoned. The observed file may still be retained as a proposal. Revision equality never substitutes for an identity check.

## 5. Snapshot and context consistency

A snapshot identifies one workspace epoch and commit sequence. A context pins that snapshot and a set of observed dependencies. Reads MUST NOT mix accepted versions. A latest read acquired after a successful commit response MUST observe that commit or a later one. Existing contexts intentionally continue observing their pinned snapshots.

Contexts are process-local leases, default 60 seconds, extendable to a maximum total lifetime of 10 minutes. Defaults are configurable and returned by capabilities. On restart, contexts expire; retained proposals do not. A request holds a strong snapshot reference while executing, so a concurrent lease expiry cannot invalidate memory beneath it. New requests after expiry fail `CONTEXT_EXPIRED`.

Read dependencies are accumulated by the authority; clients cannot silently remove them in a strict context. Reading a block records source and any supplied structural/reference context. Reading a section records section content and relevant placement/reference keys. Reading an outline or listing records collection membership. A semantic/rendered read MUST include the document reference key; a raw byte read MAY omit it only if clearly labeled raw.

Search must guard against phantom results. v0.1 records conservative `scope.membership` and `scope.content` tokens. Workspace-wide scope content advances on every accepted content change; a document/section scope advances on all changes in its range. A scope is identified by an engine-issued `scope_` handle bound to a deterministic selector. Top-k results alone are insufficient. This can reject otherwise independent writes; narrower predicate validation is a later optimization requiring equivalence tests.

Every operation touching a document also supplies its target preconditions independently of what was read. Context tracking cannot capture off-engine reads or unstated reasoning. Responses MUST declare `dependency_coverage: engine_observed`; no claim of complete semantic knowledge is permitted.

## 6. Mutation semantics

The schema in [proposal.schema.json](schemas/proposal.schema.json) specifies the accepted JSON shape. A transaction may contain up to 128 operations and touch up to 32 documents by default. V0.1 rejects overlapping source write regions or structural effects within the same transaction. Clients combine such changes into one section/source replacement. All operations resolve against the proposal's base snapshot, not sequentially against earlier operations in its array.

| Operation | Exact behavior and mandatory preconditions |
| --- | --- |
| `replace_block` | Replace owned source excluding gaps; require live block, expected source revision, same kind/one-block shape, valid context structure. |
| `replace_section` | Replace an outline section including its heading; require section-content revision, explicit expected resulting heading level and section shape. |
| `splice_source` | Apply non-overlapping byte splices against exact document-source revision; intended for adapters and complex edits; accept broader invalidation. |
| `insert_section` | Insert an explicit Markdown section at a document-level outline gap; require parent/scope membership revision and before-ID or end position. |
| `move_section` | Cut exact section bytes and insert at another outline gap within the same document; require section content/placement and destination membership revisions; reject containment cycles and heading-level changes. |
| `delete_section` | Remove exact section bytes; require section-content and placement revisions; retain tombstones/history. |
| `create_document` | Require path absence plus workspace-catalog revision; import supplied UTF-8 bytes. |
| `rename_document` | Require document-path revision, destination absence, catalog revision; no source change. |
| `delete_document` | Require document-source/path and catalog revisions; source remains in retained history. |

V0.1 has no blind replace, automatic same-paragraph merge, implied lease ownership, or arbitrary code execution operation. Conflicting simultaneous inserts at the same gap are rejected on stale membership; no claim that all appends commute is made. Clients can re-read/rebase explicitly. Independent block edits should not conflict solely because a workspace sequence advanced.

Mutation preparation parses the resulting affected documents and checks explicit shape postconditions. If an edit changes interpretation beyond the declared region, default behavior is `STRUCTURE_CHANGED`; a source-splice with document-wide revision and `allow_document_restructure:true` can authorize wider effects. Indentation, fences, link definitions, and list continuation require test coverage.

Validators MUST run outside the committer, with versioned inputs, bounded time/resources, and an explicit enabled policy. V0.1 supports built-in deterministic structural constraints; external executable validators are experimental and cannot run merely because a document contains a command. Successful results are bound to exact candidate roots/configuration and revalidated for applicability before commit.

## 7. Proposals, commits, and idempotency

Proposal state is `retained`, `accepted`, `conflicted`, `rejected`, or `abandoned`. Retaining a proposal persists its exact operations, base identity, read set, author, digest, and expiry in one durable transaction. A syntactically invalid or oversized request may be rejected without retention. A `retained` acknowledgment is not publication to readers.

Commit checks proposal ownership, expiry, idempotency, read dependencies, write preconditions, and prepared candidate state. An accepted commit consumes one workspace sequence and atomically updates every touched document, dependency token, journal record, and projection intent in the authority. A failed validation consumes no content sequence. The exact conflict outcome is retained as an attempt record. A rebase creates a new proposal linked to its predecessor; it never mutates the old proposal's evidence.

The linearization point for a commit is publication of its durably committed workspace root. The durable backend may commit first; until publication, new reads wait or use the previous root. No response acknowledging success precedes publication. If durability succeeded but publication fails, stop admission and recover before serving more latest reads. After a crash, the accepted transaction can exist even if its client never received a response.

Commit idempotency is scoped by workspace epoch, principal, and key. Store request digest and exact outcome. Same key/same request returns the original outcome; same key/different request fails `IDEMPOTENCY_MISMATCH`. Default outcome retention is 30 days. Keys older than an announced retention watermark are rejected `IDEMPOTENCY_EXPIRED`, not treated as fresh retries. Unknown random keys need an issued request ticket carrying creation epoch/time to make this rule enforceable; see protocol.

Proposal retention defaults to 7 days unless accepted; accepted proposal audit data follows history policy. Automatic expiry MUST be observable. Long-term preservation requires pinning/export. The system does not promise permanent storage of every rejected network packet.

## 8. Durability, projection, and files

V0.1 exposes one accepted-content durability mode: `durable`. It uses the storage platform's tested durable transaction settings. An experimental memory-only backend MUST use a different profile and cannot appear in durable benchmark results.

A commit response identifies accepted sequence, document revisions, and projection state. Projection is asynchronous unless the caller subsequently flushes. Projection failure never changes a durable successful commit into an apparent rejection. `flush` reports completion, timeout, blocked external edit, or storage failure while retaining accepted state.

Projection MUST preserve file permissions where safe, use same-directory temporary files and atomic rename for managed replacements, verify expected disk content, and persist projection intent. It MUST NOT follow symlinks outside the workspace. V0.1 support is local filesystems with validated rename/flush semantics; network filesystems are outside the supported authority-storage profile.

There is no unconditional atomic compare-and-replace primitive for arbitrary uncoordinated editor saves in this profile. The projector MUST avoid known external conflicts and preserve observed variants, but MUST NOT claim it captures all unobserved racing writes. Integrated editors supply base revisions and coordinated mutations. Raw whole-file overwrites retain the filesystem's limitations.

On external change: preserve observed bytes durably, identify a known base if available, attempt only a proven non-overlapping three-way rebase, otherwise retain a conflict proposal and block projection for that document. On resume, compare actual disk state before any automatic overwrite. Rename/delete conflicts use the same preservation rule. Coalesced projection may skip intermediate accepted revisions but never loses their retained history.

## 9. Derived information and freshness

Search indexes, summaries, embeddings, claim extractions, and test receipts are derived records. Each has artifact ID, generator/version/config digest, input dependency tokens, output digest, creation sequence, and freshness state. They MUST NOT be on the required durable edit path except for small deterministic invalidation records.

Freshness is evaluated against the snapshot requested, not merely the latest wall clock. v0.1 uses dependency-token comparisons and a conservative invalidation generation for broad dependencies. Work scheduling is asynchronous; absence of a scheduled job does not imply freshness. An output computed against obsolete inputs may be retained as historical but MUST NOT publish as current.

Source retrieval always works without embeddings or model services. Generated summaries MUST be marked generated, include expandable source identities, and never silently replace evidence. Dependency freshness is not factual truth or verification.

## 10. Limits, overload, and security

Default capability limits are: source document 100 MiB, request body 8 MiB, proposal changed bytes 4 MiB, response source bytes 1 MiB, 128 operations, 32 documents/transaction, 4,096 dependency keys/context, 256 contexts/workspace, 8 contexts/principal, 1,024 queued commits and 64 MiB aggregate queued request bytes. The lower of count/byte limits applies. Values are tunable within tested envelopes and MUST be discoverable.

Default engine memory budget is 512 MiB excluding OS page cache. Load documents lazily, account pinned roots/prepared candidates/chunks, cap active parse work, and evict unpinned state. Admission MUST reject or defer work before knowingly exceeding its accounted budget. Parse operations require a conservative reservation, including temporary flattening; allocator/process peaks are separately measured. No hard universal resident-set guarantee is implied by an allocator accounting budget.

Overload returns `RESOURCE_EXHAUSTED` or `BUSY` with retry advice; queues are bounded and per-principal scheduling prevents a single caller from starving others. Unsubmitted work is cancellable. Once durable commit begins, cancellation cannot mean rollback; resolve outcome through the idempotency key.

Default transport is a local Unix socket in an owner-only runtime directory, checked peer identity, bounded frames, and no public TCP listener. Workspace access implies document access in v0.1; per-block ACLs are out of scope. Parser input, paths, JSON, and bundle sizes are untrusted data. Reject path traversal, NUL, absolute paths, reserved `.smd` paths, symlink targets, and unsupported case collisions before mutation. Markdown content does not authorize tool execution. Raw HTML rendering, if offered, requires a separate sanitization policy.

## 11. History and compatibility

Retention MUST keep objects reachable from current roots, pinned checkpoints, retained contexts/proposals, projection intents, and the published history horizon. A snapshot older than the retained horizon returns `SNAPSHOT_EXPIRED`. Live contexts do not pin history forever. Incremental event cursors outside retention return `RESYNC_REQUIRED`.

V0.1 retains the latest 7 days of content history and at least the latest checkpoint per document by default; explicit pins extend this subject to quota. Compaction cannot remove current tombstone/identity records needed to prevent retargeting. A future forget operation requires an epoch/identity policy and is not an implicit optimization.

A live retained proposal additionally pins the source versions/checkpoint replay records needed to interpret its base, unless abandoned/expired. Client contexts pin their advertised snapshots until lease expiry. These pins participate in quota admission; source history cannot be pruned beneath a retained live dependency.

Protocol and store schema versions are separate. Readers MUST reject newer mandatory major versions. Unknown optional response fields are ignored. Unknown mutation fields are rejected in v0.1 to catch typos. Store migration requires backup, an exclusive authority lock, checksummed migration state, and atomic activation; downgrade is through export, never editing the version number.

## 12. Release interpretation and sources

The conformance suite proves behavior for tested cases; performance gates establish a measured envelope. Neither is a proof that arbitrary prose is correct or an unlimited-scale claim. [Validation](../planning/VALIDATION.md) defines required evidence.

Implementation references: [CommonMark 0.31.2](https://spec.commonmark.org/0.31.2/), [pulldown-cmark offset iterator](https://docs.rs/pulldown-cmark/latest/pulldown_cmark/struct.Parser.html), [SQLite WAL](https://www.sqlite.org/wal.html), [SQLite synchronization settings](https://www.sqlite.org/pragma.html#pragma_synchronous). The selected source-preserving identity and transaction behavior is SMD's proposed contract, not a guarantee supplied by those dependencies.
