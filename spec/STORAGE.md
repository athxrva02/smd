# SMD reference storage and recovery design

Status: reference implementation design for `smd-local/0.1`. Core guarantees prevail. This is a database-backed native engine with a memory read path; no custom WAL is required for the first release.

## 1. Authority and dependencies

One daemon holds an OS advisory workspace lock for its entire lifetime. The lock is on a stable `.smd/authority.lock` inode and MUST NOT be removed/replaced to break contention. Owner process metadata is diagnostic, not proof that a lock may be stolen. A second authority refuses startup. Database writes, including projection acknowledgments and retention metadata, pass through one writer thread.

Use Rust stable with an exact `rust-toolchain.toml` and checked-in `Cargo.lock`. The observed local toolchain is 1.93.0; dependency MSRVs must be checked before locking. Proposed libraries are `pulldown-cmark`, `arc-swap`, `imbl`, `rusqlite` with bundled SQLite, `serde`, `serde_json`, `uuid`, SHA-256/HMAC, bounded channels, and platform filesystem helpers. Pin tested versions at W00; documentation's `latest` is not a dependency constraint.

SQLite MUST include the WAL-reset corruption fix: SQLite 3.51.3 or a verified patched release/backport, with a preference for the current supported patched release tested at dependency lock. Record `sqlite_version()` and compile options. Do not rely on an unverified OS SQLite. The upstream [WAL documentation](https://www.sqlite.org/wal.html) records the affected/fixed versions.

Required connection configuration, verified by reading it back: `journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`, `busy_timeout=5000`. On macOS set and test `fullfsync=ON`; report filesystem/platform flush assumptions. Disable automatic checkpoint surprises on the committer and schedule bounded passive checkpoints through its maintenance queue. Start with a 16 MiB WAL checkpoint trigger, 256 MiB soft limit, 1 GiB hard admission limit. Never delete WAL/SHM manually. These values are tunable and benchmarked. [SQLite pragma behavior](https://www.sqlite.org/pragma.html#pragma_synchronous)

## 2. Workspace layout

```text
workspace/
  docs/example.md
  .smd/
    config.toml                 # human-readable settings; no authority secrets
    authority.lock
    state.sqlite                # durable content, identity, history, proposals
    state.sqlite-wal            # SQLite-managed
    state.sqlite-shm            # SQLite-managed
    runtime/                    # owner-only sockets/temp observations
    exports/                    # optional explicit exports, excluded from indexing
```

`.smd` is excluded from content discovery. Socket placement may use a per-user runtime directory keyed by workspace ID to respect Unix socket path limits. The metadata database is not mergeable through Git. Source-only copies preserve content, while a consistent backup/bundle preserves identity and history. Default file modes are 0700 for private directories and 0600 for metadata/credentials.

## 3. Durable logical tables

Implement migrations for the following logical schema. ID columns use 16-byte UUIDs internally; protocol prefixes are serialization. Sequence values are nonnegative SQLite INTEGERs. Hashes are 32-byte SHA-256 digests. JSON payloads are versioned and bounded. All referential relationships MUST be validated, including references encoded inside object payloads.

| Table and key | Required fields and indexes |
| --- | --- |
| `workspace(id)` | epoch, schema version, head sequence/root, ticket signing secret, last issuance time, retention watermarks |
| `objects(hash)` | kind, format version, payload bytes, byte length; immutable; CHECK length/hash on insertion |
| `commits(sequence)` | transaction UUID UNIQUE, principal, proposal ID, previous/new workspace roots, commit envelope, envelope digest, timestamp; index timestamp |
| `document_versions(document_id,sequence)` | path, path-key, deleted flag, dialect, source root, block-checkpoint reference, relevant revision keys; indexes document/descending sequence and path history |
| `documents_current(document_id)` | latest version sequence, normalized path-key UNIQUE for live documents, root references; updated atomically with version rows |
| `identity_current(object_id)` | document, live/tombstone state, kind, creation/deletion sequences, source/placement/section revision keys; no absolute offsets |
| `identity_deltas(sequence,object_id)` | changed metadata, lineage, explicit generated IDs, structural repair data; index object/sequence |
| `proposals(proposal_id)` | principal, versioned operations, frozen reads, base snapshot, digest, status, expiry, parent proposal; indexes principal/status/expiry |
| `attempts(ticket_kind,ticket_nonce)` | principal, proposal, request digest, terminal result bytes, expiry; kind distinguishes proposal creation/commit; UNIQUE principal/kind/nonce; index expiry |
| `projection_intents(document_id)` | desired accepted version/path, prior projected version/path/digest, pending/blocked/error status, observed conflict ID |
| `file_observations(observation_id)` | path, bytes as object root, observed digest/stat metadata, known base or unknown, retained proposal, expiry |
| `checkpoints(checkpoint_id)` | workspace sequence/root, per-document identity/range maps, format/parser version, digest, complete marker |
| `pins(pin_id)` | root/checkpoint/proposal, principal, reason, expiry/quota |
| `derived(artifact_id,version)` | generator/config, input tokens, output object, freshness metadata; index input target IDs in a dependency table |
| `index_state(index_id)` | covered snapshot/root, generation, status; indexes themselves are rebuildable |

Full workspace roots are persistent maps from document ID to document-version/root references and a persistent path catalog. Store only newly created source/tree/catalog objects and changed document/identity rows per commit. Do not copy every document or persist every absolute block offset after each insertion. Index schema is separate from normative wire schema.

The source object graph is durable accepted content. Proposals, attempts, identities, and projection intents are durable metadata. Search/token/line indexes are rebuildable. GC decisions distinguish these categories rather than treating the entire store as a cache.

## 4. Source tree and hashing

The reference implementation uses a persistent byte piece tree: immutable UTF-8 chunks, leaves describing chunk slices, and internal nodes with ordered children plus aggregate byte/line counts. Source ranges preserve original bytes. Native indexes may use dense arena allocation within one document snapshot, but never persist raw pointers.

Initial targets: internal fanout 32; leaves contain up to 32 pieces; normal text chunks 16 KiB, maximum 64 KiB, split only at UTF-8/CRLF boundaries. These are experimental layout constants recorded in benchmarks, not protocol constants. A splice path-copies affected nodes and shares unaffected nodes. Balance/split/merge rules must be deterministic and covered by randomized reference tests.

Object hashes cover `kind || format_version || length-delimited payload` with domain separation. Payload serialization is deterministic, explicitly little-endian with checked u64 lengths for native source nodes; chunks contain raw bytes. This internal version-1 object encoding is not a public standalone `.smd` file standard. Validate all lengths/counts/references before allocation and enforce depth limits. Hash collision verification compares stored payload bytes before deduplication; a mismatch is corruption, not an overwrite.

Do not hash the complete flattened document on every edit. Recompute changed object paths and revision tokens. A source-tree root is a representation digest; it is not advertised as SHA-256 of rendered source bytes. Raw source digests for export/projection are computed while streaming those bytes, outside the commit-critical path. Identical bytes with different tree shapes may have different roots.

## 5. In-memory indexes and snapshots

`WorkspaceSnapshot` is immutable and published through `ArcSwap<WorkspaceSnapshot>`. It contains epoch/sequence, persistent document/path maps, revision-key roots, and references to lazily loaded document state. Loading content for an old snapshot resolves immutable durable roots, never mutable `documents_current` rows. All current roots are durable before publication.

`LoadedDocument` contains source tree, parsed block descriptors, source interval indexes, outline, reference-definition map, and ID lookup. Use persistent maps rather than cloning an entire block hash map on every mutation. Keep parsed object allocation proportional to block count, not one heap object per source character.

Maintain source locations in an augmented ordered interval structure with lazy suffix-offset adjustment, separate start/end boundary handling, and explicit insertion gravity. Reparse changes regenerate affected intervals; unchanged suffix nodes do not each need rewrites. The reference baseline may use absolute arrays and O(B) adjustment for correctness, but optimized release gates must expose this cost. The interval implementation is not allowed to change source semantics.

Warm reads acquire a snapshot, resolve an ID, and stream selected byte slices. No SQL is needed when required objects/indexes are resident. Cold reads load the immutable source/checkpoint objects from SQLite and build missing indexes. Wire results still allocate/encode bounded output; “zero copy” is not an end-to-end promise. Do not hold a short-lived ArcSwap guard across asynchronous suspension; load a strong `Arc` for the context/request instead.

Contexts pin workspace roots, not all flattened source buffers. Cache admission accounts each unique shared allocation once, context metadata, candidate nodes, and parser scratch. Reclamation may run on a bounded background queue to avoid long destructor pauses. If reclamation falls behind, throttle admission. Long contexts expire rather than retain old roots without limit.

## 6. Parser and identity persistence

Use a `ParserAdapter` over pulldown-cmark's offset iterator for the initial full parse. Preserve missing syntax/trivia/reference-definition ranges independently. A CommonMark conformance corpus and an independent oracle are required before treating this adapter as authoritative. Never assume event offsets already form a complete lossless CST.

Every accepted commit stores exact byte splices, changed identity metadata, generated IDs, lineage, and the updated source roots. Per-document identity checkpoints capture the complete ID-to-kind/range/revision mapping at a sequence. Recovery loads the latest valid checkpoint, transforms intervals through retained splices, applies identity deltas, then parses the final source once and verifies correspondence before serving it. A mismatch blocks that document as `RECOVERY_REQUIRED`; it must not silently mint replacement IDs for previously acknowledged handles.

Write a checkpoint after 1,000 document mutations or 8 MiB of identity/splice replay data since its checkpoint, whichever comes first, and on clean export where needed. Background checkpoint capture pins a root; only its observed sequence can be marked covered. Persist checkpoint objects and the complete marker atomically. Retain the prior valid checkpoint until replacement validation. Coalesce checkpoint requests but throttle commits if replay backlog exceeds 32 MiB for one document; do not allow unbounded recovery debt.

Incremental parsing is enabled only for a documented safe invalidation algorithm. Track open containers/fences and global reference dependencies, expand to a proven parser synchronization point, and fall back to full parsing whenever equivalence is uncertain. Release tests compare incremental output to full parse after every generated mutation.

## 7. Commit pipeline

1. **Admit:** validate frame/schema/ticket/quotas, obtain proposal/read set, reserve candidate memory, and enqueue under bounded fair scheduling. Query durable prior outcome before preparing repeated work.
2. **Prepare:** workers read current immutable roots, check read/write predicates, resolve declared operations, build candidate source/index roots, parse, and produce identity deltas. Capture exact preparation-document versions and validator applicability.
3. **Revalidate:** one committer checks dependencies against the latest root. Changed mandatory predicates produce a retained terminal conflict. If only an unrelated portion of a prepared document changed, send back for re-preparation, at most twice per attempt; after that return transient `PREPARATION_RETRY` without consuming the ticket.
4. **Construct:** combine prepared touched documents into the latest workspace catalog, assign the next sequence and transaction ID, allocate revision tokens, and create a bounded immutable commit envelope. Workspace root changes in unrelated documents do not require re-parsing prepared documents.
5. **Persist:** one SQLite transaction inserts new objects/versions/deltas/commit, updates current roots/proposals, stores original idempotent outcome, and upserts projection intents. On error roll back; on ambiguous storage outcome stop writes and inspect/recover before deciding the response.
6. **Publish:** atomically publish the new root after durable SQLite commit. Mark accepted outcome visible. Signal event subscribers and invalidation workers; notifications carry the sequence and cannot be the sole history record.
7. **Respond:** return durable success with current projection status. Projection/derived work proceeds separately.

No parser, model, filesystem projection, network request, or external validator runs while holding the durable transaction open. Prepare serialization/object bytes before persistence. Within a group commit, validate members in arrival order against each preceding candidate; they form distinct sequences but share one database transaction/flush. Persist all or none. Publish the final root once; intermediate sequence snapshots remain addressable from durable history. Cap batches at 32 transactions, 1 MiB newly written payload, or 1 ms collection delay. Grouping is an optimization behind a flag until conformance passes; no success is acknowledged before the batch's durable commit.

Task read dependencies can cause true conflicts even for different write targets. Re-preparation is for independent changes, never a way to suppress stale-read rejection. Independent edits in the same document still require preparation against current source; benchmark their retry overhead explicitly.

## 8. Projection algorithm

Projection is serialized per document and desired version coalesces to the newest accepted version. Default debounce is 50 ms, with a 250 ms scheduling ceiling when healthy; these are scheduling targets, not completion guarantees for large files. `flush` bypasses debounce. A projection of an old version cannot mark a newer version projected.

For each job: pin desired version; compare observed file/path against last projected state; preserve any unexpected observation durably; stop on ambiguity. Otherwise stream exact bytes into an exclusively created same-directory temp file, preserving allowed mode bits; compute raw digest; flush file according to the platform durable policy; perform a final conflict check; rename atomically; flush parent directory where supported; enqueue projection acknowledgment containing exact version/path/digest. A writer can still race the final check; the local profile states this limitation explicitly.

Recovery recognizes temp files by durable intent and verifies digests before cleanup. A file matching the desired digest but lacking acknowledgment can be marked projected after verification. A file matching neither prior nor desired digest becomes a retained observation. Never overwrite an unknown file merely because accepted DB state is newer. Renames/deletes record both old and desired paths; disk deletion is permitted only for an expected projected digest.

Multi-file projections are not atomic. Write amplification from streaming the whole `.md` file MUST be measured. No mmap in-place mutation of a human file is allowed. Later editor/mount adapters may avoid frequent whole-file projection, but cannot silently change v0.1 visibility semantics.

## 9. Startup, failures, and recovery

Startup order: acquire lock; open compatible store; verify SQLite/configuration and epoch; allow SQLite WAL recovery; validate head-root references and recent commit envelope digests; rebuild lazy catalogs/revision roots; resolve incomplete idempotency outcomes from atomic commit records; scan projection intents versus disk; enable admission. Deep integrity scanning runs separately and reports health.

| Fault point | Required observable result |
| --- | --- |
| Before proposal persistence | No retained acknowledgment; client may retry creation ticket |
| After retained proposal commit | Proposal survives restart |
| During accepted SQLite transaction | All or none after SQLite recovery |
| After DB commit, before root publication | Recover committed root; retry returns original outcome |
| After root publication, before response | Same-ticket retry returns accepted outcome |
| During projection temp write/rename | Accepted state remains; inspect intent/disk and safely resume |
| Disk full / flush error | No false durable acknowledgment; stop writes on uncertain outcome |
| Corrupt object/checkpoint | Fail affected loads closed; use validated older checkpoint/history or explicit restore |

SQLite transactions provide storage atomicity under documented filesystem/hardware assumptions, not protection against every hardware lie. Source objects and envelopes have integrity digests; backups address media loss. Process kill, simulated write/flush faults, and OS/power-loss scenarios are distinct tests.

## 10. Backup, export, GC, and migrations

Use SQLite's [online backup API](https://www.sqlite.org/backup.html) for a consistent database snapshot, then verify the resulting head/root and checksums. Do not copy only the live `.sqlite` file while ignoring its WAL. Backup metadata records platform/tool/parser/schema versions and accepted sequence. Restore first validates into a separate directory; replacing an active store requires shutdown/exclusive lock and preserves the old store as a recoverable copy. A restore that discards newer acknowledged state starts a new workspace epoch and invalidates old contexts/tickets.

Portable export is a directory bundle containing a manifest, ordinary Markdown files, identity/checkpoint metadata, optional retained history/proposals, and per-entry digests. Paths and sizes are validated on import; symlinks are not accepted. Source-only export explicitly declares identity/history loss. Canonical metadata uses deterministic JSON with decimal-string counters; no raw native structs or pointers.

GC is mark/sweep from accepted, retained, pinned, proposal, observation, projection, and checkpoint roots. A GC pass captures a reachability generation and MUST preserve objects created or newly pinned after that capture; sweep through the writer with rechecks. Delete in bounded batches and measure pauses. Attempt/ticket and identity retention follow core policies. GC does not reset sequence numbers.

Audit hashes of roots older than the advertised history horizon are not strong reachability edges. Otherwise a chain of prior-commit hashes would prevent all historical reclamation. Current/checkpoint trees, retained proposals and explicit pins are strong edges. Exports distinguish verifiable audit hashes from retained, dereferenceable source history.

Derived invalidation must not traverse every dependent artifact inside the commit path. Advance revision/generation keys for touched scopes and enqueue bounded/coalesced work. Freshness checks compare inputs at read/publication time; fanout processing is background and carries its own watermark.

Migrations are numbered and checksummed, backed up first, run under exclusive authority ownership, and activated atomically. An interrupted migration resumes or rolls back according to its recorded state. Every supported prior schema has an upgrade fixture. Never enable experimental object encodings without a format-version discriminator.

## 11. Later backend experiment

A specialized journal must implement the same `DurableStore` contract, including proposals/tickets, atomic multi-document batches, checksummed records and commit markers, durable flush ordering, checkpoint manifests, tail recovery, reclamation, and backup. It gets a distinct store format ID. Immutable mmap snapshots, SIMD scanning, shared-memory transports, and Linux io_uring are experiments after profiles identify a bottleneck. None replaces read validation or crash tests.
