/* trace-index-template
name = "session-loops"
description = "Outline one session's loops in canonical order with UTC start timestamp, item/tool/failure counts, outcome, model, and bounded request/final-answer previews (omits session-level items without a loop_id)"
min_format = 2
default_limit = 40

[params.session]
type = "session_ref"
required = true
description = "Target session (id:<n>, native:<id>, <runtime>:<id>, or unambiguous id / >=8-char native_id prefix)"

[params.since]
type = "time"
description = "Include loops containing at least one item in [since, until] (e.g. 7d, 24h, epoch_ms, or RFC 3339 with offset)"

[params.until]
type = "time"
description = "Include loops containing at least one item in [since, until] (e.g. 1d, epoch_ms, or RFC 3339 with offset)"

[params.tail_loops]
type = "int"
min = 1
description = "Restrict output to the last N loops of the session"

[params.from_loop]
type = "int"
min = 0
description = "Lower bound on loops.session_position (inclusive)"

[params.to_loop]
type = "int"
min = 0
description = "Upper bound on loops.session_position (inclusive)"

[params.max_chars]
type = "int"
default = 160
min = 1
max = 65536
description = "Maximum characters returned in request_preview and answer_preview"
*/
SELECT
    l.loop_id,
    l.session_position,
    (
        SELECT MIN(i.occurred_at)
        FROM items AS i
        WHERE i.loop_id = l.loop_id
    ) AS started_at,
    strftime(
        '%Y-%m-%dT%H:%M:%SZ',
        (
            SELECT MIN(i.occurred_at)
            FROM items AS i
            WHERE i.loop_id = l.loop_id
        ) / 1000,
        'unixepoch'
    ) AS started_utc,
    (
        SELECT MAX(i.occurred_at)
        FROM items AS i
        WHERE i.loop_id = l.loop_id
    ) AS ended_at,
    (
        SELECT COUNT(*)
        FROM items AS i
        WHERE i.loop_id = l.loop_id
    ) AS item_count,
    (
        SELECT COUNT(*)
        FROM items AS i
        WHERE i.loop_id = l.loop_id
          AND json_extract(i.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
    ) AS tool_calls,
    (
        SELECT COUNT(*)
        FROM items AS i
        WHERE i.loop_id = l.loop_id
          AND json_extract(i.semantic, '$.role') = 'tool.output'
          AND (
              json_extract(i.semantic, '$.value.failed') = 1
              OR json_extract(i.semantic, '$.value.exit_code') <> 0
          )
    ) AS failed_tools,
    json_extract(l.end, '$.outcome') AS outcome,
    json_extract(l.model, '$.id') AS model_id,
    (
        SELECT i.item_id
        FROM items AS i
        WHERE i.loop_id = l.loop_id
          AND json_extract(i.semantic, '$.role') = 'human.request'
        ORDER BY i.loop_position, i.item_id
        LIMIT 1
    ) AS request_item_id,
    (
        SELECT substr(b.text, 1, :max_chars)
        FROM items AS i
        LEFT JOIN blobs AS b ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
        WHERE i.loop_id = l.loop_id
          AND json_extract(i.semantic, '$.role') = 'human.request'
        ORDER BY i.loop_position, i.item_id
        LIMIT 1
    ) AS request_preview,
    (
        SELECT i.item_id
        FROM items AS i
        WHERE i.loop_id = l.loop_id
          AND json_extract(i.semantic, '$.role') = 'agent.final_answer'
        ORDER BY i.loop_position DESC, i.item_id DESC
        LIMIT 1
    ) AS answer_item_id,
    (
        SELECT substr(b.text, 1, :max_chars)
        FROM items AS i
        LEFT JOIN blobs AS b ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
        WHERE i.loop_id = l.loop_id
          AND json_extract(i.semantic, '$.role') = 'agent.final_answer'
        ORDER BY i.loop_position DESC, i.item_id DESC
        LIMIT 1
    ) AS answer_preview
FROM loops AS l
WHERE l.session_id = :session
-- #if tail_loops
  AND l.loop_id IN (
      SELECT loop_id
      FROM loops
      WHERE session_id = :session
      ORDER BY session_position DESC
      LIMIT :tail_loops
  )
-- #endif
-- #if from_loop
  AND l.session_position >= :from_loop
-- #endif
-- #if to_loop
  AND l.session_position <= :to_loop
-- #endif
-- #if since
  AND EXISTS (
      SELECT 1
      FROM items AS i_since
      WHERE i_since.loop_id = l.loop_id
        AND i_since.occurred_at >= :since
        AND (:until IS NULL OR i_since.occurred_at <= :until)
  )
-- #endif
-- #if until
  AND EXISTS (
      SELECT 1
      FROM items AS i_until
      WHERE i_until.loop_id = l.loop_id
        AND i_until.occurred_at <= :until
        AND (:since IS NULL OR i_until.occurred_at >= :since)
  )
-- #endif
ORDER BY l.session_position
