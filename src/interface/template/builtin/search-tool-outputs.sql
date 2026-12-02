/* trace-index-template
name = "search-tool-outputs"
description = "Search or inspect tool.output items (excluded from FTS) paired with their calling tool metadata and match-centered previews"
min_format = 2
default_limit = 15

[params.query]
type = "string"
description = "Optional case-insensitive exact substring filter on tool.output text (also anchors match-centered preview)"

[params.session]
type = "session_ref"
description = "Filter to one session (id:<n>, native:<id>, <runtime>:<id>, or unambiguous id / >=8-char native_id prefix; omits repeated runtime/native_id columns)"

[params.runtime]
type = "string"
description = "Filter to one runtime (e.g. codex, claude, pi, antigravity, dsh)"

[params.tool_name]
type = "string"
description = "Filter to outputs whose paired calling item matches this exact tool_name"

[params.failed_only]
type = "bool"
default = false
description = "Restrict to tool.output items reporting failed=true or nonzero exit_code"

[params.since]
type = "time"
description = "Lower bound on tool.output occurred_at (e.g. 7d, 24h, epoch_ms, or RFC 3339 with offset)"

[params.until]
type = "time"
description = "Upper bound on tool.output occurred_at (e.g. 1d, epoch_ms, or RFC 3339 with offset)"

[params.include_provenance]
type = "bool"
default = false
description = "Include physical record_ids column on returned rows"

[params.max_chars]
type = "int"
default = 200
min = 1
max = 65536
description = "Maximum Unicode characters returned in preview (inclusive of ellipsis markers)"
*/
SELECT
    out.item_id AS output_item_id,
    out.session_id,
-- #if !session
    s.runtime,
    s.native_id,
-- #endif
    out.loop_id,
    out.occurred_at,
    strftime('%Y-%m-%dT%H:%M:%SZ', out.occurred_at / 1000, 'unixepoch') AS occurred_utc,
    call.item_id AS call_item_id,
    json_extract(call.semantic, '$.role') AS call_role,
    json_extract(call.semantic, '$.value.tool_name') AS tool_name,
    substr(
        COALESCE(
            (
                SELECT group_concat(json_extract(cf.value, '$.text.value'), char(10))
                FROM json_each(call.semantic, '$.value.shell_fragments') AS cf
            ),
            json_extract(call.semantic, '$.value.arguments')
        ),
        1,
        120
    ) AS command_or_args,
    json_extract(out.semantic, '$.value.exit_code') AS exit_code,
    json_extract(out.semantic, '$.value.failed') AS failed,
    json_extract(out.semantic, '$.value.runtime_truncated') AS runtime_truncated,
-- #if include_provenance
    out.record_ids,
-- #endif
    b.full_bytes,
-- #if query
    search_snippet(b.text, NULL, :max_chars, :query) AS preview
-- #else
    substr(b.text, 1, :max_chars) AS preview
-- #endif
FROM items AS out
-- #if tool_name
JOIN items AS call
    ON call.item_id = json_extract(out.semantic, '$.value.call_item_id')
-- #else
LEFT JOIN items AS call
    ON call.item_id = json_extract(out.semantic, '$.value.call_item_id')
-- #endif
CROSS JOIN sessions AS s ON s.session_id = out.session_id
-- #if query
CROSS JOIN blobs AS b
    ON b.blob_id = json_extract(out.semantic, '$.value.text.blob_id')
-- #else
LEFT JOIN blobs AS b
    ON b.blob_id = json_extract(out.semantic, '$.value.text.blob_id')
-- #endif
-- #if session
WHERE out.session_id = :session
  AND +json_extract(out.semantic, '$.role') = 'tool.output'
-- #else
WHERE json_extract(out.semantic, '$.role') = 'tool.output'
-- #endif
-- #if runtime
  AND s.runtime = :runtime
-- #endif
-- #if tool_name
  AND json_extract(call.semantic, '$.value.tool_name') = :tool_name
-- #endif
-- #if failed_only
  AND (
      json_extract(out.semantic, '$.value.failed') = 1
      OR json_extract(out.semantic, '$.value.exit_code') <> 0
  )
-- #endif
-- #if since
  AND out.occurred_at >= :since
-- #endif
-- #if until
  AND out.occurred_at <= :until
-- #endif
-- #if query
  AND instr(lower(b.text), lower(:query)) > 0
-- #endif
ORDER BY out.occurred_at DESC
