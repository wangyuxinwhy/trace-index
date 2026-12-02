/* trace-index-template
name = "read-items"
description = "Read bounded or paged verbatim text and metadata for specific verified item_ids in canonical order"
min_format = 2
default_limit = 50

[params.item_ids]
type = "list"
item_type = "item_ref"
required = true
description = "Comma-separated items.item_id values to read (up to 200; pass --limit if >50)"

[params.offset]
type = "int"
default = 1
min = 1
description = "1-based Unicode character offset into each item's content (for paging long blobs)"

[params.max_chars]
type = "int"
default = 4000
min = 1
max = 65536
description = "Maximum Unicode characters returned per item in content"

[params.include_provenance]
type = "bool"
default = false
description = "Include working_directory and physical record_ids columns"
*/
WITH resolved AS MATERIALIZED (
    SELECT
        i.item_id,
        i.session_id,
        s.runtime,
        s.native_id,
-- #if include_provenance
        s.working_directory,
-- #endif
        i.loop_id,
        l.session_position,
        i.loop_position,
        i.occurred_at,
        json_extract(i.semantic, '$.role') AS role,
        json_extract(i.semantic, '$.evidence_strength') AS evidence_strength,
-- #if include_provenance
        i.record_ids,
-- #endif
        json_extract(i.semantic, '$.value.tool_name') AS tool_name,
        json_extract(i.semantic, '$.value.call_item_id') AS call_item_id,
        json_extract(i.semantic, '$.value.exit_code') AS exit_code,
        json_extract(i.semantic, '$.value.failed') AS failed,
        json_extract(i.semantic, '$.value.runtime_truncated') AS runtime_truncated,
        b.full_bytes,
        length(CAST(b.text AS BLOB)) AS published_bytes,
        COALESCE(
            b.text,
            (
                SELECT group_concat(json_extract(cf.value, '$.text.value'), char(10))
                FROM json_each(i.semantic, '$.value.shell_fragments') AS cf
            ),
            json_extract(i.semantic, '$.value.arguments'),
            json_extract(i.semantic, '$.value.tool_name')
        ) AS full_content
    FROM items AS i
    JOIN sessions AS s ON s.session_id = i.session_id
    LEFT JOIN loops AS l ON l.loop_id = i.loop_id
    LEFT JOIN blobs AS b
        ON b.blob_id = COALESCE(
            json_extract(i.semantic, '$.value.text.blob_id'),
            json_extract(i.semantic, '$.value.summary.blob_id')
        )
    WHERE i.item_id IN (SELECT value FROM json_each(:item_ids))
)
SELECT
    r.item_id,
    r.session_id,
    r.runtime,
    r.native_id,
-- #if include_provenance
    r.working_directory,
-- #endif
    r.loop_id,
    r.session_position,
    r.loop_position,
    r.occurred_at,
    strftime('%Y-%m-%dT%H:%M:%SZ', r.occurred_at / 1000, 'unixepoch') AS occurred_utc,
    r.role,
    r.evidence_strength,
-- #if include_provenance
    r.record_ids,
-- #endif
    r.tool_name,
    r.call_item_id,
    r.exit_code,
    r.failed,
    r.runtime_truncated,
    r.full_bytes,
    r.published_bytes,
    length(r.full_content) AS text_chars,
    length(substr(r.full_content, :offset, :max_chars)) AS returned_chars,
    substr(r.full_content, :offset, :max_chars) AS content
FROM resolved AS r
ORDER BY r.session_id, COALESCE(r.session_position, -1), COALESCE(r.loop_position, -1), r.item_id
