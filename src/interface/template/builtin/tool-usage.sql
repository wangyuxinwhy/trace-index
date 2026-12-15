/* trace-index-template
name = "tool-usage"
description = "Aggregate agent.tool_call and agent.tool_call.shell invocations by (runtime, call_role, tool_name) with session counts, optional output/outcome coverage and failure counts, and latest activity"
min_format = 2
default_limit = 100

[params.runtime]
type = "string"
description = "Filter to one sessions.runtime value"

[params.session]
type = "session_ref"
description = "Filter to one session (id:<n>, native:<id>, <runtime>:<id>, or unambiguous id / >=8-char native_id prefix)"

[params.since]
type = "time"
description = "Lower bound on call occurred_at (e.g. 7d, 24h, epoch_ms, or RFC 3339 with offset)"

[params.until]
type = "time"
description = "Upper bound on call occurred_at (e.g. 1d, epoch_ms, or RFC 3339 with offset)"

[params.include_failures]
type = "bool"
default = true
description = "Join paired tool.output items to report calls_with_output, outcomes_reported, and failed_calls (failed=true or nonzero exit_code)"
*/
WITH tool_rows AS MATERIALIZED (
    SELECT
        s.runtime,
        json_extract(c.semantic, '$.role') AS call_role,
        json_extract(c.semantic, '$.value.tool_name') AS tool_name,
        c.session_id,
-- #if include_failures
        c.item_id AS call_item_id,
        o.item_id AS output_item_id,
        json_extract(o.semantic, '$.value.failed') AS failed,
        json_extract(o.semantic, '$.value.exit_code') AS exit_code,
-- #endif
        c.occurred_at
    FROM sessions AS s
    JOIN items AS c
        ON c.session_id = s.session_id
-- #if include_failures
    LEFT JOIN items AS o
        ON json_extract(o.semantic, '$.role') = 'tool.output'
       AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
-- #endif
    WHERE json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
-- #if runtime
      AND s.runtime = :runtime
-- #endif
-- #if session
      AND c.session_id = :session
-- #endif
-- #if since
      AND c.occurred_at >= :since
-- #endif
-- #if until
      AND c.occurred_at <= :until
-- #endif
)
SELECT
    runtime,
    call_role,
    tool_name,
-- #if include_failures
    COUNT(DISTINCT call_item_id) AS calls,
    COUNT(DISTINCT session_id) AS sessions,
    COUNT(DISTINCT CASE WHEN output_item_id IS NOT NULL THEN call_item_id END) AS calls_with_output,
    COUNT(DISTINCT CASE
        WHEN failed IS NOT NULL OR exit_code IS NOT NULL
        THEN call_item_id
    END) AS outcomes_reported,
    COUNT(DISTINCT CASE
        WHEN failed = 1 OR exit_code <> 0
        THEN call_item_id
    END) AS failed_calls,
-- #else
    COUNT(*) AS calls,
    COUNT(DISTINCT session_id) AS sessions,
-- #endif
    strftime('%Y-%m-%dT%H:%M:%SZ', MAX(occurred_at) / 1000, 'unixepoch') AS last_occurred_utc
FROM tool_rows
GROUP BY runtime, call_role, tool_name
ORDER BY calls DESC, runtime ASC, tool_name ASC
