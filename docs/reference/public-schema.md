---
title: Public SQL Schema
description: Public relations and their evidence semantics.
---

# Public SQL Schema

Trace Index publishes Source, Record, Session, Loop, and Item as five read-only domain relations. It also publishes `blobs` for demand-driven text access, `item_search` for conversation text candidate retrieval, and `tool_call_search` (Format 6+) for bounded tool-call input candidate retrieval. The caller-owned `session_metadata` relation adds uninterpreted JSON associations. It is independent of Runtime evidence and is not another trace domain object.

Discover the exact names, columns, SQLite types, nullability, and descriptions from the running binary:

```bash
trace-index schema list
trace-index schema get items --compact
```

## Relations

<!-- generated: relation-list — run `UPDATE_DOCS=1 cargo test generated_documentation` to refresh -->

- `sources`: Physical Runtime Trace inputs currently published by Trace Index.
- `records`: Boundary-complete physical Records. Raw bytes remain in the Source and can be read with `record inspect`.
- `sessions`: Runtime-maintained logical Agent contexts. Arrays and nested optional attributes are JSON values belonging to the Session object.
- `loops`: Outer Agent execution lifecycles. Some Adapters group Items by input when the Runtime does not expose confirmed boundaries. A missing `end` means no ending has been observed. An `end` without outcome means the boundary is known and the Runtime did not state a result.
- `items`: Individually queryable Agent program facts. `semantic` is the typed Trace Index meaning; `record_ids` identifies its physical evidence. Common filters on `semantic.role`, `occurred_at`, `semantic.value.tool_name`, and `semantic.value.call_item_id` are index-accelerated.
- `blobs`: Bounded Semantic text addressable through Item BlobRef values. Blob rows are access data, not independent trace facts.
- `item_search`: Term-oriented FTS5 candidate index (Format 5+) over pre-tokenized Item semantic text (2+ character CJK terms, words, underscore segments, split code identifiers, and `prefix*` lookups) with `bm25()` ranking. `rowid` is the matching `items.item_id`; query with `item_search(search_query('...'))` and exact-check candidate text via `blobs`. On read-only Format 2/3/4 databases, `item_search` uses legacy trigram indexing (`trigram_query('...')`).
- `tool_call_search`: Term-oriented FTS5 candidate index (Format 6+) over bounded prefixes of pre-tokenized `agent.tool_call` argument string leaves and `agent.tool_call.shell` command text (up to 1,024 bytes per leaf/command, 4,096 pre-tokenized bytes per call; excludes `tool_name` and `tool.output`) with `bm25()` ranking. `rowid` is the matching `items.item_id`; query with `tool_call_search(search_query('...'))` (or `WHERE tool_call_search MATCH search_query('...')`) and exact-check candidate text against `items.semantic`. A miss does not prove absence in long payloads; narrow by `tool_name`, `runtime`, `session`, or time and scan `items.semantic` for exhaustive matching.
- `session_metadata`: Caller-owned, uninterpreted Session JSON from the independent metadata database.

<!-- /generated -->

## Domain relations and access relations

`sources` has exactly three fields: the opaque `source_id`, canonical `locator`, and `runtime` that defines the Source's native structure. Framing, synchronization checkpoints, and publication state are implementation concerns rather than public Source attributes.

`records` locates every complete framed Record within its Source. `content_range` is a JSON half-open byte range `{start, end}` in the decoded Source stream. For a plain JSONL input these offsets are file offsets. For a compressed input they refer to the uncompressed JSONL bytes. Together with the Source locator and `fingerprint`, the range locates the original Record for verification.

`sessions` identifies a continuing Runtime context. `session_id` is an opaque Trace Index-local join key; `native_id` is the identity assigned by the named Runtime and is the value normally reported to users. `identity_record_id` anchors that identity. Some Runtimes encode the identity in the supporting Source's locator. `source_ids` is a JSON array because resume and lineage can make several Sources support one Session. `forked_from` and `delegated_from` are optional Session attributes encoded as JSON objects; a sparse private table used to store them does not create another domain object.

`loops` represents outer execution lifecycles inside a Session. Some Adapters use user input to group Items heuristically when the Runtime does not expose confirmed boundaries. `session_position` is the Loop's zero-based order inside the Session. `start_record_id` is required. Optional `end` is a JSON object containing the ending `record_id` and, when the Runtime stated a result, `outcome`. The outcome vocabulary is `completed`, `interrupted`, and `failed`.

`items` is the central fact stream. `session_id` is always present. When an Adapter associates an Item with a Loop, `loop_id` and `loop_position` are present. Order a Loop by `loop_position`. Session-scoped Items with no Loop stay queryable with both fields null. See [Supported Traces](supported-traces.md) for the evidence each Runtime provides for Loop boundaries.

Every Item has directly stored `semantic = {role, value, evidence_strength}` JSON. This is the stable SQL encoding of Trace Index's typed domain Semantic. `role` selects the valid `value` shape. `structural` and `heuristic` describe the Item's classification independently of its Loop membership.

`record_ids` is the non-empty JSON array of physical witnesses supporting the Item. Use `json_each(record_ids)` when each witness must be joined to `records`.

The domain model represents a present Semantic text member as bounded `TextContent {value, full_bytes, estimated_tokens}`. The SQL encoding does not repeat that object inside `items.semantic`: a regular text-bearing value uses `text: {blob_id}`, while `runtime.compaction_summary` uses `summary: {blob_id}`. Join that reference to `blobs` only when the query needs the bounded text or its size metadata. Runtime fields not represented by the typed Semantic contract remain in the supporting Records. Follow `record_ids` and use `record inspect` when an investigation needs the exact Runtime representation.

Start text analysis from `items`, then follow the BlobRef to `blobs`. A Blob row reached this way is the text of that Item's Semantic value. A standalone Blob row has no published domain meaning: storage may retain deduplicated or no-longer-referenced content while rebuilding an index, and the access relation does not turn that storage row into a trace fact.

## Loop model and usage

`loops.model` is optional JSON:

```text
Model {
  id: string
  effort?: string
  context_window?: integer
}
```

`id`, `effort`, and `context_window` are Runtime-reported facts for the model execution observed in that Loop. Runtime vocabulary is preserved. A missing member means the Runtime did not report it; Trace Index does not infer context capacity from a model name.

`loops.usage` is optional normalized JSON:

```text
Usage {
  input: integer
  cached?: integer
  cache_write?: integer
  output: integer
  reasoning?: integer
}
```

`input` includes all model input, including cache reads and writes. `cached` and `cache_write` are subsets of `input`, not additional amounts. `output` includes reasoning tokens, and `reasoning` is a subset of `output`. All numbers are sums of the model calls observed inside this Loop. Derive total model tokens as `input + output`; no separate total is stored. Missing usage is unknown, not zero.

Usage counts native model responses, rather than physical Records or content blocks. Repeated observations update the response instead of adding another call:

- Claude Code: within one projected Session, `message.id` identifies a response. Keep the last complete usage snapshot in Source order, including cumulative output updates. A late replay updates the Loop that first observed that response. `<synthetic>` model messages do not contribute usage. A retry with a new response id is a separate observed call, including usage reported before an error.
- Pi: within one projected Session, the persisted assistant message entry `id` identifies the response. Its content blocks share one usage snapshot; a repeated entry replaces that snapshot. Distinct entries remain separate even when all counters match. User and tool-result messages do not contribute model usage.
- Codex: `token_usage_record.turn_id` routes the latest `turn_token_usage` snapshot to its Loop, including delayed updates; response and thread counters are not added to it. Legacy `token_count` records contribute `last_token_usage` once for each previously unseen complete Session-cumulative `total_token_usage` snapshot. Repeated identical cumulative observations do not add another call. An absent or invalid cumulative counter provides no duplicate identity, so the legacy per-record observation is retained.
- DeepSeek Harness (DSH): settled assistant responses and attempts inside a Loop contribute their reported usage (falling back to the last usage chunk in the event's stream). DSH reports uncached input, cache reads, and cache writes separately; normalized `input` includes cache reads and cache writes once, and `reasoning` remains a subset of `output`. Failed retries or interrupted prefixes that report no usage do not erase committed usage from other steps in the Loop; an inconsistent or incomplete reported usage snapshot makes that Loop's aggregate usage unknown.

If Claude or Pi omits a response identity, Trace Index retains each complete usage observation rather than guessing equality from text or token counts. Missing optional counters remain unknown. The accounting scope is a projected Session in a Source: copied history in a different Session is not a globally unique billing ledger. Incomplete streamed responses can expose only intermediate counters; Trace Index does not reconstruct unreported final usage or equate trace counters with an invoice. Filtering by a Loop start timestamp selects whole Loops and differs from filtering individual response timestamps.

When an upgraded Adapter advances its projection revision, ordinary `trace-index index sync` automatically re-projects affected Sources; pass `--rebuild` to force a full re-index explicitly. Caller-owned Session metadata remains in its independent store.


## Semantic SQL encoding

The public SQL representation of top-level Semantic text uses a small reference:

```text
BlobRef {
  blob_id: integer
}
```

`blob_id` joins to the `blobs` access relation:

| Column | Meaning |
|---|---|
| `blob_id` | Opaque text reference in this index |
| `text` | Bounded text published for queries; it can be a prefix |
| `full_bytes` | UTF-8 bytes in the complete Source text before Trace Index applied its bound |
| `estimated_tokens` | Deterministic estimate over that same complete Source text |

Compare the UTF-8 byte length of `blobs.text` with `blobs.full_bytes` to determine whether the published text is complete; equality means complete, while a smaller value means a prefix. `estimated_tokens` uses the Storage Format's deterministic `ascii4_unicode1_v1` estimator: ASCII characters contribute `ceil(count / 4)` and each non-ASCII Unicode scalar contributes one. It is a corpus-size estimate, not provider billing usage.

Within the SQL encoding, `semantic.role` selects exactly one `semantic.value` shape:

| Role | Value shape | Meaning |
|---|---|---|
| `human.request` | `{text?: BlobRef, has_images: bool}` | Human input that opens a new Loop. |
| `human.steering` | `{text?: BlobRef, has_images: bool}` | Human input delivered while the current Loop is still running. |
| `agent.commentary` | `{text?: BlobRef, has_images: bool}` | Agent progress or intermediate communication emitted during a Loop. |
| `agent.final_answer` | `{text?: BlobRef, has_images: bool}` | The Agent response marked as final for a Loop. |
| `agent.reasoning` | `{representation: full \| summary \| unavailable, text?: BlobRef}` | Reasoning exposed by the Runtime as full text, a summary, or unavailable. |
| `agent.tool_call` | `{tool_name?: string, arguments?: JSON, working_directory?: string}` | A Runtime tool invocation with Agent-authored arguments. |
| `agent.tool_call.shell` | Tool-call fields plus `{shell_fragments: ShellFragment[]}` | A tool invocation whose command-bearing arguments also have parsed shell structure. |
| `agent.delegation` | `{text?: BlobRef, has_images: bool, child_session_id?: SessionId}` | Work the Agent sends to a child Agent, optionally linked to its Session. |
| `tool.output` | `{call_item_id?: ItemId, text?: BlobRef, exit_code?: integer, failed?: bool, duration_ms?: integer, runtime_truncated?: bool, runtime_output_tokens?: integer}` | The result returned by a tool, optionally linked to the calling Item. |
| `subagent.activity` | `{text?: BlobRef, has_images: bool, subagent_session_id?: SessionId}` | Intermediate activity associated with a child Session. |
| `subagent.report` | `{text?: BlobRef, has_images: bool, source_session_id?: SessionId}` | A result returned from a child Session to its parent Agent. |
| `runtime.instructions` | `{text?: BlobRef, category?: project \| user \| skill \| permission \| collaboration \| plugin \| tool_catalog}` | Instructions injected by the Runtime or harness, not Human input. |
| `runtime.context` | `{text?: BlobRef, category?: environment \| memory \| file \| session_reference \| internal, has_images: bool}` | Environment, memory, file, or Session context supplied by the Runtime, not Human input. |
| `runtime.state` | `{text?: BlobRef, has_images: bool}` | Runtime-owned state or a state change placed on the Session timeline. |
| `runtime.notice` | `{text?: BlobRef, has_images: bool}` | A Runtime-owned informational or control event placed on the Session timeline. |
| `runtime.compaction_summary` | `{summary?: BlobRef}` | A Runtime-produced summary that replaces earlier context. |
| `runtime.unknown` | `{text?: BlobRef, has_images: bool}` | Meaningful bounded Runtime content whose more specific stable role is not yet known. |

`ShellFragment` is a nested value, not another public Relation:

Its `text` member remains an inline bounded command-fragment value `{value, full_bytes, estimated_tokens}`. It is part of the structured shell value, not the top-level `value.text` or `value.summary` large-text access path.

```text
ShellFragment {
  text: {value: string, full_bytes: integer, estimated_tokens: integer}
  completeness: complete | partial
  statements: [{
    range: {start, end}
    parent_position?: integer
    connector?: string
    pipeline?: {id, position}
    invocations: [{program, argv: string[]}]
    redirects: [{source_fd?, operator, target, range: {start, end}}]
  }]
}
```

The Blob's published byte length and `runtime_truncated` describe different boundaries. The Runtime can truncate the original tool output before writing the Source; then Trace Index can independently bound the Source text before publishing it. `runtime_output_tokens` describes the Runtime's original-output measurement when reported, while `blobs.full_bytes` and `estimated_tokens` describe the complete text actually present in the Source.

Optional Tool Output fields remain absent when the Runtime supplied no evidence. In particular, a missing duration is not zero, a missing `failed` value is not success, and a missing `call_item_id` does not prove that no call occurred.

## JSON values are typed domain values

SQLite represents arrays and nested structs as JSON text. This encoding does not make their contracts open-ended. Record ranges, Loop ends, Session references, Blob references, and every Semantic variant have defined shapes.

Use SQLite JSON functions for direct projection. For example, `json_each(source_ids)` expands the Sources supporting a Session. A short filter, JSON projection, or grouping over the five Relations does not justify another permanent public Relation.

## Text retrieval

`item_search` is the canonical FTS5 candidate index for conversation text (Format 5+), not a domain object. It pre-tokenizes selected Semantic text into words, underscore-delimited segments, split code identifiers (`camelCase` / `snake_case`), and 2+ character CJK bigrams, supporting trailing `prefix*` queries on ≥4-character ASCII tokens and `bm25(item_search)` ranking. Tool calls, tool output, and runtime bookkeeping are not covered by `item_search`. Its `text` column is a contentless FTS `MATCH` operand, not a readable copy of the text: selecting `text` returns `NULL`. Candidate output is `rowid`. On Format 5+, queries against `item_search` must use `search_query('...')` (raw `MATCH` and `trigram_query('...')` are rejected with a hint). Join `rowid` to `items.item_id`, obtain the BlobRef selected by `semantic.role`, join `blobs`, and exact-check `blobs.text` because candidate retrieval is case-folded and broader than exact literal matching. Older Format 2, Format 3, and Format 4 databases remain readable in place (their `item_search` uses legacy `trigram_query('...')`, and Format 4 also exposes legacy `item_search_terms(search_query('...'))`).

`tool_call_search` is a separate contentless FTS5 candidate index (Format 6+) over bounded prefixes of tool-call inputs for `agent.tool_call` (JSON string leaves of `arguments`) and `agent.tool_call.shell` (root shell command text, falling back to `arguments` only when absent). It indexes only the first 1,024 UTF-8 bytes of each string leaf or command (prioritizing shorter leaves `<= 1,024` bytes before truncated longer leaves) and at most 4,096 pre-tokenized bytes per call (CJK text can reach this budget sooner due to bigram expansion). It exposes `rowid` (`items.item_id`) and a contentless `input_text` `MATCH` operand (selecting `input_text` returns `NULL`), using the same `detail='full'` pre-tokenized term index and `bm25(tool_call_search)` ranking as `item_search`. `tool_call_search` intentionally excludes `tool_name` (which is B-tree indexed on `items`) and `tool.output` (which is not FTS-indexed). Queries against `tool_call_search` must use `tool_call_search(search_query('...'))` (raw `MATCH` is rejected with a hint), and callers must join `rowid` to `items.item_id` and exact-check the Item's published tool input text (`shell_fragments` or `arguments`) before citing a match. Because indexing is prefix-bounded, a miss does not prove absence in long payloads and candidate counts are lower bounds; for an exhaustive search or exact count, narrow by `tool_name`, `runtime`, `session`, or time and scan `items.semantic` with `instr()` or `REGEXP`. Read-only Format 2–5 databases remain queryable without `tool_call_search`.

`blobs`, `item_search`, and `tool_call_search` are public because they provide access capabilities that the five domain relations do not provide cheaply: demand-driven large-text reads and indexed candidate retrieval. Search results still take their meaning and provenance from `items` and `records`.

## SQL helper functions

Read-only query connections expose deterministic SQLite scalar helpers alongside SQLite's built-in JSON functions:

- `search_query(query)`: builds a validated FTS5 query operand for `item_search` (Format 5+) and `tool_call_search` (Format 6+).
- `text REGEXP pattern` (implemented via SQLite's `regexp(pattern, text)` function): linear-time regular expression match returning `1`, `0`, or `NULL` if either operand is `NULL`. Prefer the infix `text REGEXP pattern` operator so operand order stays consistent with `regexp_extract`.
- `regexp_extract(text, pattern[, group])`: returns the first match (capture group `0` by default, or the specified 0-based capture group) as `TEXT`, or `NULL` on no match (including when an optional capture group did not participate) or `NULL` input.
- `regexp_extract_all(text, pattern[, group])`: returns a JSON array (`TEXT`, `'[]'` on no match, `NULL` on `NULL` input) of non-overlapping matches for direct composition with `json_each(...)`, capped at 10,000 matches per call (raising a SQL error if exceeded). When `group > 0`, matches where that optional capture group did not participate are skipped.

Invalid regex syntax or an out-of-range capture group raises a SQL error. Regular expression matching is linear-time without backtracking; narrow rows with indexed predicates before scanning large `blobs.text` values.

## Public contract and private storage

SQLite tables such as `domain_items`, `content_blobs`, `item_records`, or `session_parents` are storage choices. They may deduplicate bounded Semantic text, normalize arrays and sparse attributes, or maintain checkpoints and write-time state, but their private names and shapes are not stable query interfaces. Public `items.semantic` preserves the declared BlobRef, while the public `blobs` access relation owns text lookup. The existence of that access relation does not make Blob a domain entity.

`query run` may read those tables for index-integrity debugging. Ordinary analysis should use the declared Public Relations. A query that succeeds against a private table can still be semantically wrong and can break on the next Storage Format.

## Caller-owned Session metadata

`session_metadata` joins independent persistent user data to this index by `(runtime, native_id)`. Its `session_id` is nullable: an unmatched association remains queryable without manufacturing a Session. `metadata` is the complete caller-defined JSON text; `version` supports compare-and-set, and `updated_at` is the last committed update in UTC milliseconds. No field meaning is inferred and no Runtime Record is fabricated. Metadata writes are visible to the next query without index sync. See [Session Metadata](../how-to/session-metadata.md) for storage selection, replacement, null versus absence, and backup.
