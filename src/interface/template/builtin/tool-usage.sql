/* trace-index-template
name = "tool-usage"
description = "Aggregate agent.tool_call and agent.tool_call.shell invocations by (runtime, call_role, tool_name) with session counts, optional failure counts, and latest activity"
min_format = 2
default_limit = 100

[params.runtime]
type = "string"
description = "Filter to one runtime (e.g. codex, claude, pi, antigravity, dsh)"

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
description = "Join paired tool.output items to count calls whose output reported failed=true or nonzero exit_code"
*/
SELECT
    s.runtime,
    json_extract(c.semantic, '$.role') AS call_role,
    json_extract(c.semantic, '$.value.tool_name') AS tool_name,
-- #if include_failures
    COUNT(DISTINCT c.item_id) AS calls,
    COUNT(DISTINCT c.session_id) AS sessions,
    COUNT(DISTINCT CASE
        WHEN json_extract(o.semantic, '$.value.failed') = 1
          OR json_extract(o.semantic, '$.value.exit_code') <> 0
        THEN c.item_id
    END) AS failed_calls,
-- #else
    COUNT(*) AS calls,
    COUNT(DISTINCT c.session_id) AS sessions,
-- #endif
    strftime('%Y-%m-%dT%H:%M:%SZ', MAX(c.occurred_at) / 1000, 'unixepoch') AS last_occurred_utc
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
GROUP BY
    s.runtime,
    json_extract(c.semantic, '$.role'),
    json_extract(c.semantic, '$.value.tool_name')
ORDER BY calls DESC, s.runtime ASC, tool_name ASC
