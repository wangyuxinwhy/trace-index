/* trace-index-template
name = "recent-sessions"
description = "List recently active sessions with loop/item counts, sorted by latest item activity (since/until filter item occurred_at, including long-lived sessions and sessions without created_at)"
min_format = 2
default_limit = 30

[params.runtime]
type = "string"
description = "Filter to one runtime (e.g. codex, claude, pi, antigravity, dsh)"

[params.cwd]
type = "string"
description = "Filter sessions whose working_directory contains this substring"

[params.since]
type = "time"
description = "Lower bound on session item activity (items.occurred_at; e.g. 7d, 24h, epoch_ms, or RFC 3339 with offset)"

[params.until]
type = "time"
description = "Upper bound on session item activity (items.occurred_at; e.g. 1d, epoch_ms, or RFC 3339 with offset)"
*/
WITH summary AS (
    SELECT
        s.session_id,
        s.runtime,
        s.native_id,
        s.name,
        s.working_directory,
        s.created_at,
        (SELECT MAX(i.occurred_at) FROM items AS i WHERE i.session_id = s.session_id) AS last_occurred_at,
        (SELECT COUNT(*) FROM loops AS l WHERE l.session_id = s.session_id) AS loop_count,
        (SELECT COUNT(*) FROM items AS i WHERE i.session_id = s.session_id) AS item_count
    FROM sessions AS s
    WHERE s.session_id IS NOT NULL
-- #if runtime
      AND s.runtime = :runtime
-- #endif
-- #if cwd
      AND instr(COALESCE(s.working_directory, ''), :cwd) > 0
-- #endif
-- #if since
      AND EXISTS (
          SELECT 1
          FROM items AS i
          WHERE i.session_id = s.session_id
            AND i.occurred_at >= :since
            AND (:until IS NULL OR i.occurred_at <= :until)
      )
-- #endif
-- #if until
      AND EXISTS (
          SELECT 1
          FROM items AS i
          WHERE i.session_id = s.session_id
            AND i.occurred_at <= :until
            AND (:since IS NULL OR i.occurred_at >= :since)
      )
-- #endif
)
SELECT
    session_id,
    runtime,
    native_id,
    name,
    working_directory,
    created_at,
    last_occurred_at,
    strftime('%Y-%m-%dT%H:%M:%SZ', COALESCE(last_occurred_at, created_at) / 1000, 'unixepoch') AS last_utc,
    loop_count,
    item_count
FROM summary
ORDER BY COALESCE(last_occurred_at, created_at) DESC, session_id DESC
