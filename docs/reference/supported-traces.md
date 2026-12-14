---
title: Supported Trace Formats
description: Recognized Codex, Pi, Claude Code, Antigravity CLI, DeepSeek Harness (DSH), TraeX, WorkBuddy, legacy Kimi CLI, and trace-index/v1 canonical JSONL Sources and edge-case behavior.
---

# Supported Trace Formats

Trace Index recognizes JSONL Sources written by Codex, Pi, Claude Code, Antigravity CLI, DeepSeek Harness (DSH), TraeX, WorkBuddy, and legacy Kimi CLI, as well as explicit `trace-index/v1` canonical JSONL exports declaring any valid custom Runtime slug. A Source must provide enough Runtime evidence to establish one logical Session identity before domain facts are published.

## Common ingestion behavior

Only complete newline-terminated Records are indexed. A trailing partial line remains outside the indexed prefix until a later append completes it. Record reads are bounded; an oversized Record remains physically addressable and verifiable even when it cannot be projected into an Item.

Malformed or unrecognized Records can remain in the physical Record layer when the surrounding Source is supported. A Record contributes an Item only when the Adapter can publish a meaningful, typed Semantic fact. Runtime lifecycle bookkeeping used solely to establish Session or Loop structure is retained as evidence for those objects rather than duplicated as an Item.

Runtime payloads are not copied into an open-ended Item field. Semantic role and typed value publish facts that have earned a stable query meaning; the public SQL encoding references top-level Semantic text by `{blob_id}` and reads it through `blobs` only when needed. The Item's `record_ids` preserve the path to every exact Runtime witness. Meaningful bounded content can use `runtime.unknown` when it belongs on the timeline but its more specific purpose is not yet classified. An opaque or merely new Runtime record type remains a Record until a real query earns another Semantic contract.

## Codex

Codex rollout Sources are recognized from their `session_meta`, `response_item`, and `event_msg` structures. A structural Session header establishes identity. Runtime lifecycle records establish Loops when their start is present. Paired user-interface and model-input records can support one Item with multiple Record witnesses instead of producing duplicate Items.

Codex rollouts may be plain `.jsonl` or Zstandard-compressed `.jsonl.zst`. When discovery includes both encodings at the same base path, it selects the plain file. Pass the compressed file explicitly when the plain file is unreadable. A later sync can follow a switch between those sibling paths and preserve the published Source and Record IDs if the decoded stream retains the indexed prefix. A different or shorter sibling is skipped. Use `--rebuild` to explicitly replace existing evidence with the selected input. An invalid compressed stream fails that Source without replacing already indexed evidence. A valid stream ending in a partial JSONL line follows the same complete-line rule as a plain Source.

Codex supplies structural fields for several important judgments, including explicit lifecycle states and phased agent output. Older or untagged shapes sometimes require a fallback convention; those Semantic Items are marked `heuristic` rather than being presented as equally strong evidence.

Legacy copied forks are a query-scope exception. Their child Source physically repeats the parent's history before writing new work, but those older Sources do not publish an explicit boundary between inherited and newly occurring Records. Trace Index therefore retains the repeated Items in the child Session instead of guessing a boundary from equal text. A query that aggregates activity across a fork lineage can count that inherited prefix more than once; keep Session scope visible, follow `forked_from`, and inspect Record evidence when lineage-wide totals matter. Current paginated forks and reverted rollouts use producer-declared history boundaries and do not require text-based inference.

## Pi

Pi Sources begin from a `session` header followed by typed entries. The header establishes the Session. Pi does not provide one universal native outer-execution id, so the Adapter recognizes a Loop from the human request that starts work and uses the assistant entry's Runtime stop reason for the observed end and outcome.

Pi records parent identities and Runtime-specific message types in its entry structure. The Adapter uses those fields as evidence but does not copy them into every Item. Where the protocol exposes only a user wire role rather than stronger authorship evidence, the resulting human classification is heuristic.

## Claude Code

Claude Code Sources carry a Session identity in their records. A subagent Source names its own agent identity and projects to a separate Session with `delegated_from` pointing to the launching Session. Runtime prompt and completion structures provide Loop boundaries and outcomes when present.

Claude Code Records can form a parent-linked tree when a conversation is rewound. That Runtime topology remains in the Records and Adapter logic; it does not add another cross-Runtime domain entity. Subagent tasks, activity, and reports are published through their Semantic Item shapes and Session references.

## Antigravity CLI

Use `config init --discover` (which includes `~/.gemini/antigravity-cli/brain` when present), add `~/.gemini/antigravity-cli/brain` to the configuration, or pass that root or a CLI transcript file with its original `brain/<conversation-uuid>/.system_generated/logs/` layout explicitly. The UUID comes from that [producer-defined path](https://antigravity.google/docs/hooks). The Runtime key is `antigravity`. The Adapter accepts the CLI transcript shape observed in version 1.5.13. It reads the consolidated `transcript_full.jsonl` or `transcript.jsonl`; recursive discovery ignores chunk copies in the logs directory. If both variants are supplied, it selects the full transcript. If the selected full transcript could not be indexed and no full transcript has been indexed for that Session, pass the short file on its own until the full file is ready. A full transcript with an indexed complete prefix retains precedence even when its last line is incomplete. A later successful sync of the full transcript replaces an indexed short transcript atomically. Record IDs and locators refer to the selected Source.

Explicit user inputs start heuristic Loop groupings for navigation. Planner text is searchable as heuristic commentary. Loop counts measure those groupings, whose end and outcome stay absent. Model names, reasoning text, tool-call arguments, and per-step token accounting come from planner steps; when a checkpoint step also carries token counts, those tokens are included in the active Loop's total. Antigravity records uncached `input_tokens` separately from `cache_read_tokens`, so Loop `usage.input` stores their sum alongside `usage.cached` and `usage.output`; if any model step in a Loop lacks complete token counts, `loops.usage` stays absent rather than publishing a partial sum. A declared `run_command` with `CommandLine` supplies the planned Shell syntax and any working directory declared in the call. `MODEL/GENERIC` steps project as heuristic `tool.output` Items paired positionally to preceding `PLANNER_RESPONSE.tool_calls` slots when timestamps remain monotonic (unpaired `GENERIC` steps remain `tool.output` with `call_item_id` absent); for `run_command` outputs, an explicit `Command exited with code N.` header populates `exit_code`, `status == "ERROR"` or nonzero exit marks `failed = true`, and point-in-time `RUNNING` snapshots leave `failed` absent. Token-free checkpoints remain physical Records only. Session creation time and Session working directory are absent from the projection. Use `items.occurred_at` for event-time filters. A short transcript may already contain producer-truncated text or arguments. Blob byte counts describe the text actually retained in the selected Source.

This input scope covers local CLI transcript files. The desktop and IDE use the same path suffix, so establish that an explicitly supplied or relocated transcript came from the CLI before indexing it. Conversation databases, desktop and IDE stores, and headless stdout event streams are outside the supported input contract.

## DeepSeek Harness (DSH)

The Runtime key is `dsh`. The Adapter recognizes DeepSeek Harness v4 Session JSONL Sources (`session.v4.jsonl` and Zstandard-compressed `session.v4.jsonl.zstd`) from their version-4 Session header (with or without a working directory) and distinguishes them from Pi before projecting either format. `config init --discover` includes `~/.dsh/sessions` when present; lock files (`session.lock`) are ignored. When both plain and compressed siblings exist at the same base path, discovery selects the plain file. Switching between sibling encodings preserves Source and Record identities when the decoded stream retains the indexed prefix; a divergent or shorter sibling is skipped unless `--rebuild` is passed. An invalid compressed stream fails that Source atomically without replacing indexed evidence, and a valid stream ending in a partial JSONL line follows the same complete-line rule as plain Sources.

DSH provides explicit Session metadata (including fork and subagent parent lineage), native turn boundaries and outcomes, model configuration and context capacity, producer-attributed human versus synthetic inputs, reasoning and assistant text blocks, tool calls (including parsed shell structure for declared shell tools), correlated tool outputs, subagent delegations and reports, and compaction summaries. Lifecycle, inbox-queue, and control bookkeeping records remain in the physical Record layer without creating duplicate timeline Items.

Existing Format 5 indexes receive an additive in-place Runtime-constraint upgrade on a write-mode open without changing the storage format or rebuilding unrelated tables. Read-only opens never modify the database.

## TraeX

The Runtime key is `traex`. The Adapter accepts Codex-compatible rollout Records with a Trae provider Session header, or JSONL files in the native `~/.trae/cli/sessions` layout. It projects appended `history_mutation` items through the shared Codex mapping; replacement history is retained as Records without replaying duplicate Items. Plain JSONL and Zstandard siblings use the same complete-line and encoding-switch rules as Codex. `config init --discover` includes `~/.trae/cli/sessions` when present.

## WorkBuddy / CodeBuddy

The Runtime key is `workbuddy` for the Responses-style JSONL protocol shared by these clients. `config init --discover` includes existing `~/.workbuddy/projects`, `~/.workbuddy-ai/projects`, and `~/.codebuddy/projects` roots. Adding roots to an existing configuration is explicit; discovery does not continually add newly created roots. The Adapter recognizes typed message, reasoning, function-call, result, and title Records with a Session identity. Shared bookkeeping such as a file-history snapshot requires the native project path to distinguish it from Claude Code.

User messages provide heuristic Loop groupings. A complete user-query envelope, optionally preceded by Runtime reminder blocks, is separated from its Runtime context; unwrapped user-role input remains heuristic human evidence. Internal compaction, context, and skipped/error notices do not open user Loops. Assistant text, exposed raw reasoning, image presence, tool arguments, call-to-output links, declared Bash commands, structured exit codes, model identity from assistant metadata, and ranked Session titles are projected when available. Items observed before a user request remain Session-level Items.

The last completed assistant message is a heuristic final-answer candidate only while no later assistant generation, reasoning, tool call, or tool result establishes continued execution. Appending such activity reclassifies the candidate as commentary on the next sync. Message completion does not establish an outer execution outcome: Loop end and outcome remain absent. Usage, native outer-execution identities, lineage, and subagent relationships are not currently projected. Bookkeeping and unsupported native shapes remain Records; the Adapter does not infer those missing facts from text or message adjacency.

## Legacy Kimi CLI (Python)

The adapter targets the archived Python `kimi-cli` (producer contract: 1.52.0). It does not support the current Kimi Code CLI layout under `~/.kimi-code/sessions`, where logs live in `agents/<id>/wire.jsonl`.

The Runtime key is `kimi`. Automatic discovery looks under `~/.kimi/sessions`. Keep the native `sessions/<workspace-hash>/<session-uuid>/` layout when moving traces. The directory UUID identifies the Session. Under `subagents/<agent-id>/`, each child has a parent-scoped native ID (`<session-uuid>/subagents/<agent-id>`) and a `delegated_from` reference when its parent is indexed. Subagent inputs project as `agent.delegation`. Session `name` remains absent.

The preferred Source is the versioned `wire.jsonl` event log (1.x metadata header). Discovery waits for two newline-terminated wire Records, the header and a following line. Until then it selects the active `context.jsonl` model history when available. The first successful wire sync atomically replaces the indexed context for that identity. Promotion requires an accepted header and at least one timestamped event envelope with a string message type and an object payload. A failed promotion preserves the previous projection. To use a readable context before wire promotion, pass its path explicitly. Rotated contexts can repeat history. They, mutable `state.json` settings, and task artifacts are excluded. Forwarded child events remain parent Records. Index the child directory to query its own execution.

Wire turn starts and ends delimit Loops. An end can follow success, cancellation, or failure, so outcome stays absent. Wire events supply timestamps, inputs, steering, exposed reasoning, text, tool calls and ID-correlated outputs. The last assistant text parts before an observed turn end are heuristic final-answer candidates when no subsequent step or tool activity continued the work. A declared `Shell` call with complete command arguments provides shell structure. Fragmented arguments retain their supporting Records. The tool error flag describes the invocation; the process exit code stays absent. Loop usage sums step token reports only when every observed step supplied counts.

Context-only user messages give heuristic request groupings. System prompts, tagged context injections and tagged compaction summaries have separate Runtime roles. Context assistant text is heuristic commentary. Context checkpoints and token-count snapshots remain Records. Context event times, native turn IDs, model identity, working directory and session creation time are unavailable from these mappings.

## Canonical JSONL (`trace-index/v1`)

External exporters, converters, and custom Agent Runtimes that do not have a built-in native Adapter can write standard JSONL files directly in the `trace-index/v1` interchange format and index them through ordinary `[[roots]]` or positional `index sync` paths.

The opening line must declare `"format": "trace-index/v1"`, `"type": "session"`, a lowercase `"runtime"` slug matching `[a-z][a-z0-9_-]{0,63}` (excluding the reserved name `canonical`), and a non-empty `"id"`. Optional session header fields are `"ts"` (RFC 3339 string or integer epoch milliseconds), `"name"`, `"cwd"`, `"forked_from"`, and `"delegated_from"`. Additional exporter metadata fields remain intact in the physical Record.

Subsequent lines carry `"type"` and optional `"ts"`:

- `session_info`: updates session `"name"` or `"cwd"`.
- `loop_start`: opens an explicit Loop with optional `"id"` and `"model"` (`{id, effort?, context_window?}`).
- `loop_end`: closes the active Loop with optional `"outcome"` (`completed`, `interrupted`, or `failed`), `"model"`, and `"usage"` (`{input, output, cached?, cache_write?, reasoning?}`).
- `item`: publishes one domain Item with `"role"` from the public `SemanticRole` vocabulary and role-appropriate fields (`text`, `has_images`, `call_id`, `name`, `args`, `cmd`, `cmd_lang`, `workdir`, `output`, `exit_code`, `failed`, `duration_ms`, `truncated`, `output_tokens`, `representation`, `linked_session_id`, `scope`, and `evidence`). Empty or omitted text still publishes the Item so authorship is preserved; `"evidence": "heuristic"` marks heuristic evidence. When no `loop_start` is emitted, non-session items group into implicit Loops at `human.request` boundaries.

Missing fields remain absent; Trace Index never invents tool activity, reasoning, model identity, token usage, or Loop outcomes. Existing Format 5 databases gain the `canonical` Adapter and open Runtime slug constraints in place on a write-mode open; `session metadata` also accepts any valid custom Runtime slug.

## Runtime evolution

Runtime field names and shapes vary by version. Adapters are maintained against the Runtime implementation and validated against real Sources. The public contract defines the resulting Semantic facts, not every Runtime mapping. Callers use Semantic for supported queries and inspect supporting Records when a question depends on a Runtime-specific field or version.

An absent field remains absent. Trace Index does not infer process exit codes, duration, failure, completion, or text that the Runtime did not report. This keeps missing evidence distinguishable from a zero or successful result.
