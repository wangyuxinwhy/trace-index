---
title: Query Indexed Facts
description: Explore public relations with selective, bounded, read-only SQL.
---

# Query Indexed Facts

Trace Index publishes five domain objects, three text-access relations, and caller-owned Session metadata:

```text
sources  records  sessions  loops  items  blobs  item_search  tool_call_search  session_metadata
```

Start by discovering the current binary's templates and SQL contract:

```bash
trace-index query template list
trace-index schema list
trace-index schema get sessions loops items blobs --compact
```

The compact form shows names, SQLite types, and nullability. Pass one or more relation names to `schema get`, and omit `--compact` when a field's meaning is not yet clear.

## Run or customize named SQL templates

Common investigation workflows are packaged as transparent read-only SQL templates with typed parameters (`string`, `int`, `bool`, `enum`, `list`, `time`, `session_ref`, `item_ref`) bound through native SQLite `:param` placeholders (zero text interpolation):

```bash
trace-index query template list
trace-index query template show session-transcript
trace-index query template run recent-sessions -p since=7d --format tsv
trace-index query template run session-transcript -p session=1 -p tail_loops=5 --format tsv
```

Every template is inspectable SQL. Pass `--render` to resolve typed parameters (such as `session_ref` or relative `time` like `7d`) against the index read-only and print the expanded SQL plus bound JSON parameters without executing it. You can then adapt the SQL and execute it with `query run --params-json`:

```bash
trace-index query template run shell-calls -p program=cargo -p since=7d --render
```

You can also add reusable custom `.sql` templates under `<config_dir>/templates/*.sql` with a leading `/* trace-index-template ... */` TOML metadata block and optional `-- #if <param>` / `-- #if !<param>` / `-- #if <param>=<value>` / `-- #else` / `-- #endif` line conditionals. Built-in templates are a starting baseline: use `query run` for one-off questions, and start from `query template show <BUILTIN>` or `--render` when saving a recurring domain query as a user template. User templates cannot shadow built-in names and are validated read-only by `trace-index config check`.

Key built-in template defaults:
- `recent-sessions` sorts by latest item activity (`last_occurred_at`, falling back to `created_at`), and `since` / `until` filter item activity (`items.occurred_at`) so long-lived sessions and runtimes without `created_at` remain discoverable.
- `search-tool-calls` (Format 6+) searches or lists `agent.tool_call` and `agent.tool_call.shell` calls paired with `tool.output` status in recency order; when `query` is supplied, it uses `tool_call_search(search_query(...))` candidate lookup plus case-insensitive exact substring verification and match-centered `input_preview` over bounded tool arguments/commands (`query` does not search `tool_name`; use `tool_name` to filter by tool name).
- `search-tool-outputs` searches or inspects `tool.output` items (which are intentionally excluded from `item_search` and `tool_call_search` FTS) paired with their calling tool metadata (`call_item_id`, `tool_name`, `command_or_args`, `exit_code`, `failed`, `runtime_truncated`) and match-centered previews.
- `session-loops` maps a session's loops in canonical order with UTC start timestamp, item/tool/failure counts, outcome, model, and bounded `human.request` / `agent.final_answer` previews before expanding full transcripts (omits session-level items without a `loop_id`).
- `session-transcript` defaults to the conversation spine (excluding `runtime.*`, `agent.reasoning`, tools, and provenance columns unless enabled via `include_runtime`, `include_reasoning`, `include_tools`, `include_provenance`, or explicit `roles`) and supports `since` / `until` time-window filtering.
- `read-items` reads bounded or offset-paged verbatim text (`offset`, `max_chars`) and full metadata (`full_bytes`, `published_bytes`, `text_chars`, `returned_chars`) for specific verified `item_ids` without dumping surrounding transcript ranges.
- `tool-usage` aggregates `agent.tool_call` and `agent.tool_call.shell` invocations by `(runtime, call_role, tool_name)` with call counts, session counts, optional `calls_with_output`, `outcomes_reported`, and `failed_calls` (`include_failures`, default `true`), and latest UTC activity.
- `search-items`, `search-tool-calls`, `search-tool-outputs`, `session-transcript`, `item-context`, and `read-items` accept `-p include_provenance=true` when physical `record_ids` (and session/directory metadata on `session-transcript`, `item-context`, and `read-items`) are needed. When `-p session` is passed to `search-items`, `search-tool-calls`, or `search-tool-outputs`, repeated `runtime`/`native_id` columns are omitted because the target session is already fixed.

## Run custom parameterized SQL

Run one bounded, read-only SQL statement via positional `<SQL>`, `--sql <SQL>`, `--file <PATH>`, `--stdin`, or piped stdin (pass `--format tsv` for tab-separated rows on stdout; incompleteness and cell-truncation notices are written to stderr only when a bound is hit):

```bash
trace-index query run \
  "SELECT working_directory, COUNT(*) AS sessions
     FROM sessions
    GROUP BY working_directory
    ORDER BY sessions DESC
    LIMIT 20"
```

For multiline SQL or dynamic parameters, use stdin or a UTF-8 file together with `--params-json '<JSON>'` (preserves JSON integer, real, null, and string types) and/or repeatable `-p/--param key=value` (binds as `TEXT` and overrides matching keys) rather than string concatenation:

```bash
trace-index query run --params-json '{"runtime":"codex"}' --stdin <<'SQL'
SELECT s.runtime,
       json_extract(i.semantic, '$.role') AS role,
       COUNT(*) AS items
FROM items i
JOIN sessions s USING (session_id)
WHERE s.runtime = :runtime
GROUP BY s.runtime, json_extract(i.semantic, '$.role')
ORDER BY items DESC;
SQL

trace-index query run --file analysis.sql
```

## Read Semantic values and text references

SQLite stores nested domain values as JSON text. Use SQLite JSON functions instead of treating JSON as an opaque string. Top-level Semantic text is different: `value.text`, or `value.summary` for a compaction summary, contains `{blob_id}` and the bounded text lives in the `blobs` access relation.

For example, human and Agent text is referenced by the `text` member selected by the Item's `semantic.role`:

```sql
SELECT item_id,
       json_extract(semantic, '$.role') AS role,
       b.text,
       b.full_bytes,
       json_extract(semantic, '$.evidence_strength') AS strength
FROM items AS i
JOIN blobs AS b
  ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
WHERE json_extract(i.semantic, '$.role') = 'human.request'
ORDER BY i.occurred_at DESC
LIMIT 20;
```

Use `semantic.role`, `semantic.value`, and `semantic.evidence_strength` for indexed facts. Do not join `blobs` when the query only needs roles, counts, timestamps, tool metadata, or another non-text value. When the task asks about an exact Runtime field that Semantic does not publish, expand the Item's `record_ids` and inspect the supporting Record.

## Restore one Loop

Items associated with a Loop have a zero-based `loop_position`. Some Runtimes only support heuristic grouping. Check [Supported Traces](../reference/supported-traces.md) before interpreting a Loop as an observed execution boundary.

```sql
SELECT loop_position,
       semantic
FROM items
WHERE loop_id = 1
ORDER BY loop_position;
```

Do not infer completion from the last Item. Read the Loop boundary and Runtime-declared outcome:

```sql
SELECT loop_id,
       session_position,
       start_record_id,
       end
FROM loops
WHERE session_id = 1
ORDER BY session_position;
```

`session_position` is the stable Session-level order.

`end IS NULL` means no ending Record has been observed. A non-null `end` always contains `record_id`; its optional `outcome` member is `completed`, `interrupted`, or `failed` when the Runtime stated a result. A missing `outcome` does not imply success or failure.

Model identity and token usage belong to the same Loop boundary:

```sql
SELECT loop_id,
       session_position,
       json_extract(model, '$.id') AS model,
       json_extract(model, '$.effort') AS effort,
       json_extract(model, '$.context_window') AS context_window,
       json_extract(usage, '$.input') AS input_tokens,
       json_extract(usage, '$.cached') AS cached_tokens,
       json_extract(usage, '$.output') AS output_tokens,
       json_extract(usage, '$.input') + json_extract(usage, '$.output') AS total_tokens
FROM loops
WHERE session_id = 1
ORDER BY session_position;
```

`cached` and `cache_write` are already included in `input`; `reasoning` is already included in `output`. Do not add subsets twice. Missing usage means the Runtime did not report enough information, not that the Loop used zero tokens.

Some Items belong to a Session but not to a Loop. For those Items, `loop_id` and `loop_position` are both NULL. Query them explicitly when Session-level context matters:

```sql
SELECT item_id, semantic
FROM items
WHERE session_id = 1 AND loop_id IS NULL
ORDER BY occurred_at, item_id;
```

## Find what a person asked

Do not infer authorship from a Runtime protocol convention. Trace Index publishes that judgment directly as `semantic.role`:

```sql
SELECT s.working_directory,
       i.occurred_at,
       b.text AS request,
       json_extract(i.semantic, '$.evidence_strength') AS strength
FROM items i
JOIN sessions s USING (session_id)
LEFT JOIN blobs b
  ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
WHERE json_extract(i.semantic, '$.role') = 'human.request'
ORDER BY i.occurred_at DESC
LIMIT 20;
```

`human.request` opens a Loop. `human.steering` is human input delivered while a Loop is already open. `semantic.evidence_strength = 'structural'` means the judgment rests on Runtime structure; `heuristic` means it rests on a weaker convention and should be reported as such when attribution matters.

Semantic role is also evidence ownership. When a conclusion says that a person requested, decided, approved, rejected, or corrected something, the supporting text must come from a Human Item. An adjacent `agent.commentary` or `agent.final_answer` Item shows what the Agent proposed; chronological proximity does not turn that proposal into Human confirmation. If the Human response does not clearly accept or reject the proposal, preserve that distinction instead of silently resolving it.

## Report aggregate coverage

Before reporting an aggregate over a scoped Item population, check whether an optional Semantic member or optional relationship prevents some Items from contributing a value. State all three quantities: the intended population, contributors, and missing values. An inner join to the optional value can silently shrink the denominator; missing is not zero, and a contributor count is not a population count. Deliberate search, role, time, and project filters define the scoped population and do not require comparison with excluded Items.

## Inspect the evidence for candidate Sessions

Start Session discovery with the narrow facts the question supplies: Runtime, time, working directory, or matching Item text. After identifying candidate Session ids, inspect their published identity, optional relationships, and physical Sources together:

```sql
SELECT session.session_id,
       session.runtime,
       session.native_id,
       session.created_at,
       session.working_directory,
       session.forked_from,
       session.delegated_from,
       source.source_id,
       source.locator
FROM sessions AS session
LEFT JOIN json_each(session.source_ids) AS support
LEFT JOIN sources AS source ON source.source_id = support.value
WHERE session.session_id IN (1, 2)
ORDER BY session.session_id, source.source_id;
```

`working_directory` describes the Runtime context, while each Source `locator` identifies a physical trace input supporting the Session. These are queryable facts, not an automatic relevance decision. Read a small number of Items relevant to the question from each candidate when the answer depends on what work the Session actually performed.

`session_id` is an opaque Trace Index-local key intended for joins. `native_id` is the identity assigned by the Runtime. When reporting a list of Sessions, include `runtime` and `native_id`. Include `session_id` when it helps continue SQL investigation.

## Scope by project and time

Materialize a selective Session set before joining Items:

```sql
WITH bounds AS (
  SELECT unixepoch('2026-01-01T00:00:00Z') * 1000 AS start_ms,
         unixepoch('2026-01-02T00:00:00Z') * 1000 AS end_ms
), scoped AS MATERIALIZED (
  SELECT session_id
  FROM sessions
  WHERE working_directory = '/path/to/project'
)
SELECT i.occurred_at,
       json_extract(i.semantic, '$.role') AS role,
       b.text
FROM scoped
CROSS JOIN bounds
JOIN items i USING (session_id)
LEFT JOIN blobs b
  ON b.blob_id = CASE
       WHEN json_extract(i.semantic, '$.role') = 'runtime.compaction_summary'
         THEN json_extract(i.semantic, '$.value.summary.blob_id')
       ELSE json_extract(i.semantic, '$.value.text.blob_id')
     END
WHERE i.occurred_at >= bounds.start_ms
  AND i.occurred_at < bounds.end_ms
ORDER BY i.occurred_at, i.item_id
LIMIT 50;
```

Times are epoch milliseconds. Use half-open intervals for complete dates. `sessions.created_at` and `items.occurred_at` describe domain time; Source synchronization metadata does not prove when an interaction happened.

Check [Supported Traces](../reference/supported-traces.md) for Runtime coverage before choosing filters. A Session with an absent `working_directory` cannot be scoped by that column. Event time remains queryable when `items.occurred_at` is present, even if Session creation time is absent.

Every stored time is a UTC instant: the Adapters convert each Runtime timestamp's offset before storing it, and query results return the same milliseconds regardless of the machine that runs the query. A calendar date in a person's time zone is a different boundary from the same date in UTC, so write the boundary with its offset instead of assuming `Z`:

```sql
SELECT unixepoch('2026-09-07T00:00:00+08:00') * 1000 AS start_ms,
       unixepoch('2026-09-08T00:00:00+08:00') * 1000 AS end_ms;
```

Keep the instant in machine-facing output and convert only when a person reads the result. Format with the reader's fixed offset and state that offset in the text, for example `strftime('%Y-%m-%d %H:%M', occurred_at / 1000, 'unixepoch', '+08:00')` reported as `2026-09-07 21:40 +08:00`; substitute the offset of the person reading the result. Do not use the SQLite `'localtime'` modifier: it reads the time zone of the host running the query, so the same Item renders differently on different machines and the result carries no offset a reader could verify.

## Analyze tool calls and outputs as Items

There is no derived tool-call View. Calls and outputs remain separate Items so the timeline stays truthful. A Tool Output points back to its call through `semantic.value.call_item_id` when the Runtime supplied enough evidence to resolve it.

Tool names and shell classification differ across Runtimes, and a Runtime's tools can span both `agent.tool_call` and `agent.tool_call.shell`. When auditing tool activity across a corpus, narrow in three steps instead of scanning raw `items.semantic` text:

1. Inspect the actual `(runtime, call_role, tool_name)` distribution and outcome coverage with `trace-index query template run tool-usage --format tsv`.
2. Sample matching tool calls and paired output status with `trace-index query template run search-tool-calls -p query='target-token' --format tsv` (or filter by `-p tool_name=...`, `-p failed_only=true`, `-p runtime=...`, or `-p session=...`; `query` searches bounded tool arguments and shell commands on Format 6+, not `tool_name`).
3. When you need to extract and aggregate structured tokens across matching tool call inputs from every Runtime, combine `tool_call_search(search_query('...'))` with exact verification, `regexp_extract_all(...)`, and `json_each(...)` in custom `query run` SQL:

```sql
WITH candidates AS (
  SELECT c.item_id,
         c.session_id,
         json_extract(c.semantic, '$.value.tool_name') AS tool_name,
         CAST(
           COALESCE(
             (
               SELECT group_concat(json_extract(cf.value, '$.text.value'), char(10))
               FROM json_each(c.semantic, '$.value.shell_fragments') AS cf
             ),
             json_extract(c.semantic, '$.value.arguments')
           ) AS TEXT
         ) AS input_text
  FROM tool_call_search(search_query('target-token')) AS fts
  JOIN items AS c ON c.item_id = fts.rowid
  WHERE json_extract(c.semantic, '$.role')
        IN ('agent.tool_call', 'agent.tool_call.shell')
)
SELECT s.runtime,
       c.tool_name,
       m.value AS extracted_value,
       COUNT(*) AS occurrences,
       COUNT(DISTINCT c.item_id) AS calls
FROM candidates AS c
JOIN sessions AS s USING (session_id)
JOIN json_each(
  regexp_extract_all(c.input_text, 'target-token/([a-z0-9_-]+)', 1)
) AS m
WHERE instr(lower(COALESCE(c.input_text, '')), 'target-token') > 0
GROUP BY s.runtime, c.tool_name, m.value
ORDER BY calls DESC, occurrences DESC
LIMIT 20;
```

Join tool calls directly to `tool.output` Items so SQLite probes the `call_item_id` expression index:

```sql
SELECT json_extract(c.semantic, '$.value.tool_name') AS tool_name,
       COUNT(DISTINCT c.item_id) AS calls,
       COUNT(o.item_id) AS outputs,
       SUM(
         json_extract(o.semantic, '$.value.failed') IS NOT NULL
         OR json_extract(o.semantic, '$.value.exit_code') IS NOT NULL
       ) AS outcomes_reported,
       SUM(
         json_extract(o.semantic, '$.value.failed') = 1
         OR json_extract(o.semantic, '$.value.exit_code') <> 0
       ) AS reported_failures,
       ROUND(AVG(json_extract(o.semantic, '$.value.duration_ms')), 1) AS average_duration_ms
FROM items AS c
LEFT JOIN items AS o
  ON json_extract(o.semantic, '$.role') = 'tool.output'
 AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
WHERE json_extract(c.semantic, '$.role')
      IN ('agent.tool_call', 'agent.tool_call.shell')
GROUP BY json_extract(c.semantic, '$.value.tool_name')
ORDER BY calls DESC
LIMIT 20;
```

Avoid wrapping a large right-hand table such as `items` in a CTE before a `LEFT JOIN`: SQLite may materialize the entire CTE instead of probing an expression index on the underlying table. Use a direct `LEFT JOIN items` with unary `+` on the left-hand `item_id`, and check `EXPLAIN QUERY PLAN` when writing custom joins over large corpora.

Expression indexes in SQLite match exact canonical JSON path spelling: write `json_extract(semantic, '$.role')`, `json_extract(semantic, '$.value.tool_name')`, and `json_extract(semantic, '$.value.call_item_id')` rather than `semantic->>'$.role'` or quoted keys such as `'$.\"role\"'`, which bypass expression indexes and fall back to scanning `items`. Similarly, omitting unary `+` on `= +c.item_id` changes comparison affinity and prevents SQLite from seeking `call_item_id`.

NULL is an absent Runtime fact, not zero. Report outcome coverage before interpreting failure rates. A call with no linked output may still have happened; the trace may simply lack a resolvable result.

No additional View is needed to find calls that took more than one minute:

```sql
SELECT call.item_id AS call_item_id,
       json_extract(call.semantic, '$.value.tool_name') AS tool_name,
       output.item_id AS output_item_id,
       json_extract(output.semantic, '$.value.duration_ms') AS duration_ms
FROM items AS output
LEFT JOIN items AS call
  ON call.item_id = json_extract(output.semantic, '$.value.call_item_id')
WHERE json_extract(output.semantic, '$.role') = 'tool.output'
  AND json_extract(output.semantic, '$.value.duration_ms') > 60000
ORDER BY duration_ms DESC;
```

This query only includes outputs whose Runtime reported a duration. It does not silently treat unknown durations as zero.

When starting from a selective set of tool calls and joining their outputs in the reverse direction (`call LEFT JOIN output`), use unary `+` on `call.item_id` so SQLite's comparison matches the expression index on `json_extract(output.semantic, '$.value.call_item_id')` with an index seek rather than scanning outputs:

```sql
SELECT call.item_id AS call_item_id,
       json_extract(call.semantic, '$.value.tool_name') AS tool_name,
       output.item_id AS output_item_id,
       json_extract(output.semantic, '$.value.exit_code') AS exit_code
FROM items AS call
LEFT JOIN items AS output
  ON json_extract(output.semantic, '$.role') = 'tool.output'
 AND json_extract(output.semantic, '$.value.call_item_id') = +call.item_id
WHERE json_extract(call.semantic, '$.role') = 'agent.tool_call.shell'
ORDER BY call.occurred_at DESC
LIMIT 50;
```

When output size or completeness matters, read both observation boundaries:

```sql
SELECT item_id,
       length(CAST(b.text AS BLOB)) = b.full_bytes AS source_text_complete,
       b.full_bytes AS source_text_bytes,
       b.estimated_tokens AS estimated_source_tokens,
       json_extract(i.semantic, '$.value.runtime_truncated') AS runtime_truncated,
       json_extract(i.semantic, '$.value.runtime_output_tokens') AS runtime_output_tokens
FROM items AS i
JOIN blobs AS b
  ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
WHERE json_extract(i.semantic, '$.role') = 'tool.output'
ORDER BY b.full_bytes DESC
LIMIT 20;
```

`source_text_complete = false` means Trace Index published only a prefix of the text present in the Source. It is derived from `blobs.text` and `blobs.full_bytes` rather than stored independently. `runtime_truncated = true` means the Runtime had already truncated the original tool output before the Source text was written. Either condition can hold independently.

For a shell-aware call, inspect the nested semantic structure with JSON paths rather than joining permanent syntax Views:

```sql
SELECT item_id,
       json_extract(
         semantic,
         '$.value.shell_fragments[0].statements[0].invocations[0].program'
       ) AS first_program
FROM items
WHERE json_extract(semantic, '$.role') = 'agent.tool_call.shell'
LIMIT 20;
```

## Match and extract patterns with regular expressions

Read-only SQL connections register linear-time regular expression helpers (`REGEXP`, `regexp_extract`, and `regexp_extract_all`) backed by Rust's `regex` engine (no catastrophic backtracking). Narrow candidates first using indexed filters such as `runtime`, `session_id`, `semantic.role`, `occurred_at`, `item_search`, or `tool_call_search`, then apply regex matching or extraction to the scoped text:

- `text REGEXP pattern` returns `1` on match, `0` otherwise, or `NULL` when either operand is `NULL`.
- `regexp_extract(text, pattern[, group])` returns the first match (group `0` by default, or the specified capture group) as text, or `NULL` when unmatched (including when an optional capture group did not participate) or given `NULL`.
- `regexp_extract_all(text, pattern[, group])` returns a JSON array of non-overlapping matches (up to 10,000 matches per call, raising a SQL error if exceeded; `'[]'` on no match, `NULL` on `NULL` input) so you can unnest and aggregate extracted tokens directly with `json_each(...)`. When `group > 0`, matches where that optional capture group did not participate are skipped.

For boolean filtering without extraction, use `text REGEXP pattern`:

```sql
SELECT i.item_id,
       i.occurred_at
FROM items AS i
JOIN blobs AS b
  ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
WHERE i.session_id = 1
  AND json_extract(i.semantic, '$.role') = 'tool.output'
  AND b.text REGEXP 'error\[[A-Z0-9]+\]'
ORDER BY i.occurred_at DESC
LIMIT 50;
```

When extracting a match, filter on `regexp_extract(...) IS NOT NULL` in a single pass rather than combining `REGEXP` and `regexp_extract` on the same column, so SQLite reads and decompresses each `blobs.text` value only once:

```sql
SELECT item_id,
       error_code
FROM (
  SELECT i.item_id,
         i.occurred_at,
         regexp_extract(b.text, 'error\[([A-Z0-9]+)\]', 1) AS error_code
  FROM items AS i
  JOIN blobs AS b
    ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
  WHERE i.session_id = 1
    AND json_extract(i.semantic, '$.role') = 'tool.output'
)
WHERE error_code IS NOT NULL
ORDER BY occurred_at DESC
LIMIT 50;
```

To count every repeated pattern occurrence across a scoped set of Items, compose `regexp_extract_all` with `json_each`:

```sql
SELECT m.value AS matched_token,
       COUNT(*) AS occurrences,
       COUNT(DISTINCT i.item_id) AS items
FROM items AS i
JOIN blobs AS b
  ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
JOIN json_each(regexp_extract_all(b.text, 'error\[([A-Z0-9]+)\]', 1)) AS m
WHERE i.session_id = 1
  AND json_extract(i.semantic, '$.role') = 'tool.output'
GROUP BY m.value
ORDER BY occurrences DESC
LIMIT 20;
```

## Return to physical evidence only when needed

`record_ids` is a non-empty JSON array of the physical Records supporting an Item. Expand it only when the task needs provenance:

```sql
SELECT i.item_id,
       witness.value AS record_id,
       r.source_id,
       r.source_position,
       r.fingerprint
FROM items i
CROSS JOIN json_each(i.record_ids) AS witness
JOIN records r ON r.record_id = witness.value
WHERE i.item_id = 1;
```

The `records` relation contains byte ranges and fingerprints, not raw Runtime JSON. Join `sources` for the locator. Use `record inspect` only for an explicit raw-evidence request or index-integrity debugging.

## Work within query bounds

Start with counts, groups, identities, and bounded snippets. Templates declare a `default_limit` that feeds the same row budget unless `--limit` is passed explicitly. When `complete` is false, the returned rows are only part of the result set. Follow the report's `hint`: narrow the scope, aggregate before fetching rows, return fewer or smaller columns, or continue from a stable, unique `ORDER BY` key. A nonzero `cells_truncated` means selected values are prefixes even when all rows were returned. When using `--format tsv`, inspect stderr for the same incompleteness and cell-truncation notices (stderr is empty when complete and untruncated; see `docs get reference/output-contract`). Raise a budget only for selected material that the claim actually needs.

Public relations are the normal facts for analysis. Internal storage tables are implementation details even if SQLite can technically read them.
