/* trace-index-template
name = "search-tool-calls"
description = "Search or list agent.tool_call and agent.tool_call.shell calls paired with tool.output status; when query is supplied (Format 6+), uses tool_call_search candidates over bounded input prefixes (first 1,024 bytes per leaf/command, up to 4,096 pre-tokenized bytes per call; not exhaustive on long payloads) + exact substring verification (query does NOT search tool_name — use tool_name to filter by tool name)"
min_format = 6
default_limit = 20

[params.query]
type = "string"
description = "Optional case-insensitive literal substring filter over tool input arguments/shell commands (uses tool_call_search(search_query()) candidates over bounded prefixes — first 1,024 bytes per leaf/command, up to 4,096 pre-tokenized bytes per call — plus exact substring verification and match-centered preview; a miss does not prove absence in long payloads, and query does NOT search tool_name)"

[params.tool_name]
type = "string"
description = "Filter to calls matching this exact semantic.value.tool_name"

[params.runtime]
type = "string"
description = "Filter to one sessions.runtime value"

[params.session]
type = "session_ref"
description = "Filter to one session (id:<n>, native:<id>, <runtime>:<id>, or unambiguous id / >=8-char native_id prefix; omits repeated runtime/native_id columns)"

[params.exclude_session]
type = "session_ref"
description = "Exclude one already-indexed session (id:<n>, native:<id>, <runtime>:<id>, or unambiguous id / >=8-char native_id prefix)"

[params.since]
type = "time"
description = "Lower bound on call occurred_at (e.g. 7d, 24h, epoch_ms, or RFC 3339 with offset)"

[params.until]
type = "time"
description = "Upper bound on call occurred_at (e.g. 1d, epoch_ms, or RFC 3339 with offset)"

[params.failed_only]
type = "bool"
default = false
description = "Restrict to calls whose paired tool.output reported failed=true or nonzero exit_code"

[params.include_provenance]
type = "bool"
default = false
description = "Include physical record_ids column on returned rows"

[params.max_chars]
type = "int"
default = 200
min = 1
max = 65536
description = "Maximum Unicode characters returned in input_preview (inclusive of ellipsis markers)"
*/
WITH candidates AS (
    SELECT
        c.item_id,
        c.session_id,
        c.loop_id,
        c.occurred_at,
        json_extract(c.semantic, '$.role') AS call_role,
        json_extract(c.semantic, '$.value.tool_name') AS tool_name,
        CAST(
            COALESCE(
                NULLIF(json_extract(c.semantic, '$.value.shell_fragments[0].text.value'), ''),
                json_extract(c.semantic, '$.value.arguments')
            ) AS TEXT
        ) AS input_text
-- #if query
    FROM tool_call_search(search_query(:query)) AS fts
    JOIN items AS c ON c.item_id = fts.rowid
-- #else
    FROM items AS c
-- #endif
-- #if runtime
    JOIN sessions AS s_filter ON s_filter.session_id = c.session_id
-- #endif
    WHERE +json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
-- #if tool_name
      AND json_extract(c.semantic, '$.value.tool_name') = :tool_name
-- #endif
-- #if runtime
      AND s_filter.runtime = :runtime
-- #endif
-- #if session
      AND c.session_id = :session
-- #endif
-- #if exclude_session
      AND c.session_id <> :exclude_session
-- #endif
-- #if since
      AND c.occurred_at >= :since
-- #endif
-- #if until
      AND c.occurred_at <= :until
-- #endif
)
SELECT
    c.item_id,
    c.session_id,
-- #if !session
    s.runtime,
    s.native_id,
-- #endif
    c.loop_id,
    c.occurred_at,
    strftime('%Y-%m-%dT%H:%M:%SZ', c.occurred_at / 1000, 'unixepoch') AS occurred_utc,
    c.call_role,
    c.tool_name,
-- #if query
    search_snippet(c.input_text, NULL, :max_chars, :query) AS input_preview,
-- #else
    substr(c.input_text, 1, :max_chars) AS input_preview,
-- #endif
    o.item_id AS output_item_id,
    json_extract(o.semantic, '$.value.exit_code') AS exit_code,
    json_extract(o.semantic, '$.value.failed') AS failed,
-- #if include_provenance
    json_extract(o.semantic, '$.value.duration_ms') AS duration_ms,
    (SELECT i_rec.record_ids FROM items AS i_rec WHERE i_rec.item_id = c.item_id) AS record_ids
-- #else
    json_extract(o.semantic, '$.value.duration_ms') AS duration_ms
-- #endif
FROM candidates AS c
-- #if !session
CROSS JOIN sessions AS s ON s.session_id = c.session_id
-- #endif
LEFT JOIN items AS o
    ON json_extract(o.semantic, '$.role') = 'tool.output'
   AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
WHERE 1 = 1
-- #if query
  AND instr(lower(COALESCE(c.input_text, '')), lower(:query)) > 0
-- #endif
-- #if failed_only
  AND (
      json_extract(o.semantic, '$.value.failed') = 1
      OR json_extract(o.semantic, '$.value.exit_code') <> 0
  )
-- #endif
ORDER BY c.occurred_at DESC, c.item_id DESC
