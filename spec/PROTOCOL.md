# SMD protocol 0.1

Binding: [core specification](SMD-0.1.md). The native library is the semantic API. CLI, local RPC, and MCP MUST call it rather than independently implementing edit/recovery behavior.

## 1. Transport and negotiation

The daemon uses JSON-RPC 2.0 over a Unix domain stream socket. Each message is a four-byte unsigned big-endian payload length followed by that many UTF-8 JSON bytes. Maximum frame is 8 MiB; reject oversized lengths before allocation. JSON-RPC request IDs are strings, not transaction identities. No JSON-RPC batch requests in v0.1. Notifications are advisory; durable changes are read through cursors. A malformed/truncated frame closes the connection and does not authorize a mutation.

The client first calls `smd.capabilities`. Response includes protocol/profile, workspace ID/epoch, supported dialects/operations, store and parser versions, durability mode, byte/count/time limits, oldest retained snapshot/event sequence, current accepted sequence, projection health, and server instance UUID. Unsupported mandatory capabilities fail before context creation. No remote endpoint is started by default.

Each response is either JSON-RPC `result` or `error`. Application failures use error code `-32000` and `data.kind`; invalid JSON/method/params use standard JSON-RPC errors. Error data contains `retryable`, `retry_after_ms` when appropriate, and relevant object IDs/revision tokens subject to workspace permissions. IDs never expose data from another workspace.

Use named-object parameters only. Reject duplicate JSON keys, invalid Unicode strings and unknown mutation fields. Mutation calls require a request ID; notification-form mutation requests are discarded without execution. Request/proposal digests use SHA-256 over a method-domain prefix and [RFC 8785 canonical JSON](https://www.rfc-editor.org/rfc/rfc8785) of validated semantic parameters. Exclude transport ID, deadlines, ticket bytes and retry count from the semantic digest; retain every operation/precondition/context binding. Counters above interoperable JSON integer range are strings. Framing is an SMD transport binding of [JSON-RPC 2.0](https://www.jsonrpc.org/specification), not a change to JSON-RPC itself.

## 2. Method inventory

| Method | Parameters | Result and consistency |
| --- | --- | --- |
| `smd.capabilities` | `{}` | Limits/profile/health, no pinned view |
| `smd.context.open` | optional snapshot, lease milliseconds | Context ID, snapshot, expiry, budget; latest is default |
| `smd.context.renew` | context ID, requested extension | New expiry within total lifetime/resource caps |
| `smd.context.close` | context ID | Idempotent release; no effect on retained proposals |
| `smd.outline` | context, document ID/path, depth, cursor, limit | Addressable outline, revisions, page cursor, dependency coverage |
| `smd.read` | context, target IDs or document ranges, byte budget, raw flag | Exact source, revisions, source coordinates, omissions, accumulated read-set generation |
| `smd.search` | context, literal query, scope, cursor, limit | Source hits at context snapshot, index watermark, predicate guard; optional search capability |
| `smd.changes` | cursor, scope, limit, wait milliseconds | Ordered matching commits, continuation cursor, resync status |
| `smd.propose` | proposal schema | Durable proposal ID/digest, read-set summary, retention deadline, commit ticket |
| `smd.commit` | commit schema | Original or new commit outcome and separate projection state |
| `smd.proposal.get` | proposal ID | Exact retained payload, attempts, status, metadata |
| `smd.proposal.abandon` | proposal ID, expected proposal revision | Durable abandonment; never undoes an accepted commit |
| `smd.proposal.rebase` | proposal ID, new context, explicitly revised operations | New immutable proposal linked to old; no blind automatic rewrite |
| `smd.flush` | minimum accepted sequence, document scope, timeout | Projected/pending/blocked per document; cannot retract accepted state |
| `smd.reconcile` | document/path, optional known base, observed bytes | Retained file observation, imported proposal/conflict, projection block state |
| `smd.export` | snapshot, destination, include history flag | Snapshot-consistent bundle manifest and checksums |
| `smd.health` | `{}` | Admission, recovery, projection, memory, queue and store health |

Administrative init/import/backup/restore/check/GC operations are CLI/library only in v0.1. No arbitrary SQL or shell endpoint is exposed. A metadata-only task claim is not secretly implemented as an unguarded text edit.

## 3. Contexts and budgets

`context.open` returns `snapshot:{epoch,sequence}`. Paths resolve at that snapshot; ID is the preferred persistent handle. The authority accumulates observation keys from all successful reads. A partial response records every dependency needed by what it actually returns, plus collection guards needed for pagination/omissions. Invalid requests add no dependencies. If the context would exceed its read-set quota, fail before returning an untracked read.

The native client serializes context operations in v0.1. Concurrent use of one context returns `CONTEXT_BUSY`; separate contexts may run concurrently. This makes proposal read-set capture deterministic. `propose` freezes the accumulated dependency set at its returned `read_set_generation`, without closing the context. Later reads cannot change an already retained proposal.

Source budgets count original UTF-8 content bytes, not JSON escape expansion or metadata. Maximum total encoded frame still applies. Clients may request a smaller byte budget; the default is 64 KiB. The engine MUST NOT split a UTF-8 scalar or CRLF pair. A block too large to fit is returned as a descriptor and omitted source with a range continuation. No truncation is silent.

Optional tokenizer integrations return tokenizer ID/version and token count, but byte budgeting remains the normative v0.1 limit. A token count for one tokenizer is never advertised as universal. `include_context` returns ancestor headings, requested reference definitions, and explicit dependency keys; it does not silently generate a summary.

Pagination cursors bind method, context snapshot, query/scope/options, and last stable sort key; they are opaque, authenticated tokens. A changed query or expired context invalidates the cursor. Every page from one context uses the same snapshot. Defaults: 100 items/page, maximum 1,000; oversized source is chunked independently.

## 4. Dependencies and proposal creation

A proposal request contains `context_id`, operations, optional extra preconditions, and optional parent proposal. Server-recorded reads are mandatory and cannot be removed by specifying fewer preconditions. Extra preconditions can strengthen but never weaken validation. An operation's mandatory expected revision is required even if the same object was read previously.

On syntactic validation and quota admission, atomically persist the immutable payload, all observed dependencies, author, payload digest, retention expiry, and commit-ticket issuance. A `retained` response is durable. Structural validation may already identify a bad proposal; it remains inspectable as `rejected` if retention was acknowledged.

The response includes candidate affected IDs and generated IDs only after their allocation is persisted. Never allocate different object IDs when retrying an accepted proposal. Proposal creation itself is made idempotent with an optional issued `proposal_ticket` obtained from `context.open` on request; without a ticket, a repeated creation can produce two retained proposals but cannot double-commit one ticket. The CLI uses proposal tickets by default. Ticket mechanics are the same as commit tickets below, in a separate namespace.

For proposal-ticket retries, lookup an authenticated original outcome before requiring the original context to remain live. A replay returns the original proposal/read set, not a newly captured generation. A ticket is bound to its issuing context and principal; first use freezes the exact normalized proposal-request digest. Later reuse with a different payload fails `IDEMPOTENCY_MISMATCH`. The outcome and retained proposal are written atomically.

## 5. Commit tickets and retry behavior

The engine issues an opaque `commit_ticket` when retaining a proposal. It encodes version, workspace epoch, principal, immutable proposal ID, random nonce, issuance/expiry, and an HMAC-SHA-256 authentication tag. A workspace secret persisted in store metadata signs tickets; it never appears in logs or ordinary content exports. Backup preserves it; reset changes epoch/secret. The ticket nonce is the idempotency key.

On commit: authenticate ticket and principal, check exact prior outcome first, then enforce ticket expiry. A valid known outcome is replayed while retained. A verified expired ticket without retained outcome returns `IDEMPOTENCY_EXPIRED`. Unknown/malformed/other-proposal tickets cannot create fresh writes. The authority clamps its issuance clock to the last persisted issuance time and logs clock regressions. Changing request JSON-RPC ID does not change request identity.

Commit response timeouts or disconnects imply an unknown outcome. Clients retry the same ticket and proposal; they MUST NOT create a fresh ticket to resolve uncertainty. Retrying a conflicted outcome returns that outcome; rebasing requires a new proposal and ticket. Retrying a successful commit never reruns validators, source edits, or side effects.

## 6. Example transaction

IDs below use UUID values solely to illustrate shape. Engine-generated IDs and tokens are copied by clients.

```json
{
  "context_id": "ctx_00000000-0000-4000-8000-000000000001",
  "operations": [{
    "type": "replace_block",
    "document_id": "doc_00000000-0000-4000-8000-000000000002",
    "block_id": "blk_00000000-0000-4000-8000-000000000003",
    "expected_source": "r:00000000-0000-4000-8000-000000000004:11",
    "expected_kind": "paragraph",
    "markdown": "Allow up to 30 seconds for the request to complete."
  }],
  "additional_preconditions": [{
    "kind": "block.source",
    "target_id": "blk_00000000-0000-4000-8000-000000000005",
    "revision": "r:00000000-0000-4000-8000-000000000004:9"
  }]
}
```

The extra dependency may represent the requirement defining the timeout. If it changes while the runbook block stays unchanged, commit fails `STALE_READ`. Server-recorded reads are retained even if the extra array is omitted.

```json
{
  "proposal_id": "prop_00000000-0000-4000-8000-000000000006",
  "commit_ticket": "opaque-ticket-returned-by-the-authority"
}
```

Successful result shape:

```json
{
  "status": "accepted",
  "transaction_id": "tx_00000000-0000-4000-8000-000000000007",
  "snapshot": {"epoch": "00000000-0000-4000-8000-000000000004", "sequence": "12"},
  "durability": "durable",
  "replayed": false,
  "documents": [{
    "document_id": "doc_00000000-0000-4000-8000-000000000002",
    "source_revision": "r:00000000-0000-4000-8000-000000000004:12",
    "projection": "pending"
  }]
}
```

`NO_CHANGE` returns the current relevant revisions and persists a ticket outcome without consuming a content sequence. A successful replay returns the original accepted result with `replayed:true`; projection health MAY be attached separately as current metadata, never substituted for original outcome fields.

## 7. Error contract

| Kind | Meaning | Client action |
| --- | --- | --- |
| `STALE_READ` | Recorded input changed | Read a new context; revise/rebase proposal |
| `WRITE_CONFLICT` | Target mandatory source/placement changed | Inspect both revisions; create new proposal |
| `STRUCTURE_CHANGED` | Candidate violates declared shape/effect boundary | Expand explicit edit scope or correct source |
| `AMBIGUOUS_TARGET` | Identity/lineage unresolved | Resolve through current outline; never blind retry |
| `TARGET_DELETED` | Addressed object tombstoned | Inspect lineage/history |
| `CONTEXT_EXPIRED` / `SNAPSHOT_EXPIRED` | Required view unavailable | Open a fresh view; retained proposal remains inspectable |
| `CONTEXT_BUSY` | Concurrent operation on one context | Serialize or use another context |
| `RESYNC_REQUIRED` | Change cursor precedes event retention | Fetch a new snapshot |
| `INDEX_NOT_READY` | Search cannot honor requested snapshot | Wait or explicitly request bounded scan |
| `PREPARATION_RETRY` | Unrelated concurrent edit invalidated prepared document root | Same-ticket retry; no final conflict outcome recorded |
| `BUSY` / `RESOURCE_EXHAUSTED` | Capacity/queue/memory limit | Respect backoff; no implied proposal retention |
| `PROJECTION_BLOCKED` | Observed external change blocks materialization | Inspect retained observation/reconcile |
| `IDEMPOTENCY_MISMATCH` / `IDEMPOTENCY_EXPIRED` | Retry identity unsafe | Inspect original operation or reconcile outcome |
| `PROPOSAL_EXPIRED` | Payload no longer eligible to commit | Recreate only after reading current state |
| `INVALID_RANGE` / `UNSUPPORTED_ENCODING` | Unsupported source coordinates/bytes | Correct request; disk file remains intact |
| `STORE_UNAVAILABLE` / `RECOVERY_REQUIRED` | Cannot establish safe accepted state | Stop writes; restore store health |
| `UNSUPPORTED_VERSION` / `UNSUPPORTED_OPERATION` | Capability absent | Negotiate supported behavior |
| `INVALID_PATH` / `UNAUTHORIZED` | Boundary/access violation | Correct path/access; do not repeat unchanged |

Precedence for deterministic validation is access/profile, ticket prior outcome, expiry, object existence, write revisions, read revisions, operation shape. Return all bounded conflicts within the selected category, ordered by dependency kind and ID; `truncated:true` marks an incomplete list. No error is a promise of rollback after durable commit; uncertain failures use outcome lookup.

## 8. Events and search

Changes contain accepted sequence, transaction ID, touched documents/blocks, invalidated scopes, and a projection-status reference. They exclude complete source by default. Cursors contain epoch/sequence and any intra-commit offset. Filtering advances across nonmatching commits so a quiet scope can resume correctly. `wait_ms` is capped at 30,000; disconnect does not delete history. Notifications may coalesce; `changes` supplies the authoritative stream.

Search v0.1 is lexical, optional, and snapshot-exact. If an asynchronously built index cannot answer that snapshot, return `INDEX_NOT_READY`; a client may explicitly request a size-bounded source scan. Never silently label older results current. Historical index retention may be narrower than source retention and is advertised. Generated summaries and embeddings use separate optional capabilities later.

## 9. CLI and MCP

CLI verbs map to methods: `smd init`, `import`, `outline`, `read`, `search`, `propose --file`, `commit --proposal --ticket-file`, `changes`, `flush`, `reconcile`, `export`, `backup`, `restore`, `check`, `gc`, `serve`. JSON input uses files/stdin; shell interpolation is unnecessary. `--json` emits machine responses, errors go to stderr, and exit statuses distinguish success (0), conflict (2), invalid request (3), unavailable/overload (4), and uncertain commit outcome (5).

The MCP adapter is a thin process calling the same library/client. It exposes context/outline/read/propose/commit/changes/flush tools with bounded descriptions. It MUST return actual conflict data and must not invoke a model to invent a merge. Administrative restore/GC is not offered to agents by default.

## 10. Concrete read and lifecycle records

The following field contract removes adapter-specific defaults. `?` means optional; all other listed request fields are required. Unknown read-only request fields return invalid params as well; forward compatibility applies to optional response fields, not silent acceptance of request typos.

| Type | Fields |
| --- | --- |
| `Snapshot` | `epoch: UUID`, `sequence: decimal-string` |
| `DocumentSelector` | exactly one of `document_id: doc-ID` or `path: relative-path` |
| `ContextRef` | `context_id: ctx-ID` |
| `ReadTarget` | exactly one of `{block_id}`, `{section_id}`, or `{document_id,start,end}` |
| `SourceItem` | ID/kind/document, snapshot, source/placement revisions, source range, exact `markdown` when included, source-byte count, omitted flag, optional continuation cursor |
| `OutlineItem` | heading block ID, parent outline ID/null, level, display title, section-content/placement/membership revisions, source range/bytes |
| `ReadEnvelope` | context/snapshot, items, emitted source bytes, omissions with reasons, read-set generation, `dependency_coverage:engine_observed`, optional next cursor |
| `Scope` | engine-issued scope handle returned for a selector such as whole workspace, document, section or path-prefix; membership/content revisions included |
| `Conflict` | kind, target ID, expected/actual revision, current snapshot, optional original-source reference, truncated flag; source is fetched separately |

| Method | Exact request fields / defaults |
| --- | --- |
| `context.open` | `snapshot?:Snapshot` (latest), `lease_ms?:integer` (60000), `issue_proposal_ticket?:bool` (false); returns context, snapshot, expiry, change cursor, optional proposal ticket |
| `context.renew` | `context_id`, `extend_ms`; returns expiry; fails if already expired |
| `context.close` | `context_id`; returns `closed:true` even if already closed/unknown to this server instance |
| `outline` | `context_id`, `document:DocumentSelector`, `depth?:integer` (6, max 64), `limit?:integer` (100), `cursor?:string`; returns ReadEnvelope with OutlineItems and scope tokens |
| `read` | `context_id`, `targets:ReadTarget[]` (1–128), `byte_budget?:integer` (65536), `raw?:bool` (false), `include_context?:bool` (true), `cursor?:string`; returns ReadEnvelope |
| `search` | `context_id`, `query:string` (literal Unicode substring, 1–1024 bytes), `scope_id`, `limit?:integer` (100), `cursor?:string`, `allow_scan?:bool` (false); sort by path then source offset then ID; returns source matches, snapshot/watermark, guard tokens |
| `changes` | `cursor:string|null`, `scope_id?:string` (workspace), `limit?:integer` (100), `wait_ms?:integer` (0, max 30000); null starts at current head and returns its cursor, not unbounded old history |
| `proposal.get` | `proposal_id`; returns payload/frozen dependencies/status/expiry and attempts |
| `proposal.abandon` | `proposal_id`, `expected_proposal_revision`; returns final status and new metadata revision; accepted proposals cannot be abandoned |
| `proposal.rebase` | `proposal_id`, `context_id`, `operations`, `additional_preconditions?`, `proposal_ticket?`; returns a new retained proposal and ticket |
| `flush` | `minimum_sequence:decimal-string`, `document_ids?:doc-ID[]` (all touched since prior projection), `timeout_ms?:integer` (5000, max 30000); returns per-document accepted/projected revisions and states |
| `reconcile` | `path`, `markdown:string`, `known_base?:Snapshot`; returns observation/proposal IDs and block state; observed bytes over RPC frame limit require native streaming import/watcher, not silent truncation |
| `export` | `snapshot:Snapshot`, `destination:string`, `include_history?:bool` (false); RPC destination restricted to a fresh `.smd/exports/<name>`; CLI native export may use an explicitly supplied destination |
| `health` / `capabilities` | empty object |

An outline depth/page limit does not mean omitted descendants were read; record collection guards and report omissions. UTF-8 source chunk continuation must preserve target ordering and original context. Parent section IDs are null for document root; before-section null means end of that parent's outline children. Inserted/moved section heading levels must remain greater than their destination parent and must not absorb unintended sibling sections; reject ambiguous structural placement. A move additionally validates source and destination scope effects, even if one explicit placement token suffices to encode the source neighborhood.

Path comparisons preserve the supplied spelling and follow the supported filesystem's identity/collision rules. Do not Unicode-normalize source or rename files implicitly. Cross-platform bundle import reports collisions under the destination rules. Extra generated metadata never authorizes writing arbitrary export paths.
