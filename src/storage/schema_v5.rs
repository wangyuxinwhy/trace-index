//! Storage format 5, shaped around the five public domain objects.
//!
//! Format 5 keeps per-blob `zstd` compression and `WITHOUT ROWID` `item_records`
//! from Format 4, promotes the term-oriented FTS5 access relation (`unicode61`
//! with `detail = 'full'` and Rust pre-tokenization) into the single
//! `item_search` relation, and removes the redundant trigram table.

pub(crate) const STORAGE_FORMAT: u32 = 5;

pub(crate) const CREATE_SCHEMA: &str = r"
PRAGMA foreign_keys = ON;

-- Database-wide projection policy. Mixing these limits would make otherwise
-- identical Sources publish different facts depending on which sync touched
-- them last, so a non-empty index has exactly one immutable policy row.
CREATE TABLE indexing_policy (
    singleton                    INTEGER PRIMARY KEY CHECK (singleton = 1),
    max_indexed_record_bytes     INTEGER NOT NULL CHECK (max_indexed_record_bytes > 0),
    max_published_text_bytes     INTEGER NOT NULL CHECK (max_published_text_bytes > 0)
);

-- Physical evidence ---------------------------------------------------------
-- Domain fields are `id`, `path`, and `runtime`. The remaining columns are
-- operational checkpoint and diagnostic state used by `index sync/status`.
CREATE TABLE trace_sources (
    id                  INTEGER PRIMARY KEY,
    adapter             TEXT    NOT NULL,
    path                TEXT    NOT NULL UNIQUE,
    file_size           INTEGER NOT NULL DEFAULT 0,
    modified_ns         INTEGER NOT NULL DEFAULT 0,
    indexed_bytes       INTEGER NOT NULL DEFAULT 0,
    indexed_lines       INTEGER NOT NULL DEFAULT 0,
    indexed_fingerprint TEXT    NOT NULL DEFAULT '',
    status              TEXT    NOT NULL DEFAULT 'new',
    last_error          TEXT,
    updated_at          TEXT    NOT NULL DEFAULT CURRENT_TIMESTAMP,
    adapter_revision    INTEGER NOT NULL DEFAULT 0,
    projection_revision INTEGER NOT NULL DEFAULT 1,
    CHECK (adapter IN ('codex', 'claude', 'pi', 'antigravity', 'dsh', 'traex', 'workbuddy', 'kimi', 'canonical'))
);

CREATE TABLE trace_records (
    id              INTEGER PRIMARY KEY,
    source_id       INTEGER NOT NULL REFERENCES trace_sources(id) ON DELETE CASCADE,
    seq             INTEGER NOT NULL,
    byte_offset     INTEGER NOT NULL,
    byte_length     INTEGER NOT NULL,
    raw_hash        TEXT    NOT NULL,
    ts_ms           INTEGER,
    parse_status    TEXT    NOT NULL,
    parse_error     TEXT,
    native_type     TEXT,
    oversized       INTEGER NOT NULL DEFAULT 0,
    UNIQUE(source_id, seq),
    CHECK (byte_length >= 0)
);

-- Program facts -------------------------------------------------------------
CREATE TABLE domain_sessions (
    id                  INTEGER PRIMARY KEY,
    runtime             TEXT    NOT NULL,
    native_id           TEXT    NOT NULL,
    UNIQUE(runtime, native_id),
    CHECK (length(runtime) BETWEEN 1 AND 64 AND runtime GLOB '[a-z]*' AND runtime NOT GLOB '*[^a-z0-9_-]*' AND runtime <> 'canonical')
);

-- Relational storage for Session.source_ids and the Session facts contributed
-- by each Source. This lets one changed Source be replaced without erasing the
-- other Sources that support the same logical Session.
CREATE TABLE session_sources (
    session_id INTEGER NOT NULL REFERENCES domain_sessions(id) ON DELETE CASCADE,
    source_id  INTEGER NOT NULL UNIQUE REFERENCES trace_sources(id) ON DELETE CASCADE,
    identity_record_id INTEGER NOT NULL REFERENCES trace_records(id),
    created_at INTEGER,
    name TEXT,
    working_directory TEXT,
    PRIMARY KEY(session_id, source_id)
);

-- Sparse storage for the two optional Session attributes. The row kind is
-- projected back into forked_from or delegated_from; it is not public data.
CREATE TABLE session_parents (
    session_id        INTEGER NOT NULL REFERENCES domain_sessions(id) ON DELETE CASCADE,
    source_id         INTEGER NOT NULL REFERENCES trace_sources(id) ON DELETE CASCADE,
    kind              TEXT    NOT NULL,
    target_native_id  TEXT,
    target_locator    TEXT,
    record_id         INTEGER NOT NULL REFERENCES trace_records(id),
    PRIMARY KEY(session_id, kind, source_id),
    CHECK (kind IN ('forked_from', 'delegated_from')),
    CHECK ((target_native_id IS NOT NULL) <> (target_locator IS NOT NULL))
);

CREATE TABLE domain_loops (
    id              INTEGER PRIMARY KEY,
    session_id      INTEGER NOT NULL REFERENCES domain_sessions(id) ON DELETE CASCADE,
    source_id       INTEGER NOT NULL REFERENCES trace_sources(id) ON DELETE CASCADE,
    ordinal         INTEGER NOT NULL,
    session_position INTEGER NOT NULL,
    native_id       TEXT,
    start_record_id INTEGER NOT NULL REFERENCES trace_records(id),
    end_record_id   INTEGER REFERENCES trace_records(id),
    outcome         TEXT,
    model           TEXT,
    usage           TEXT,
    UNIQUE(source_id, ordinal),
    CHECK (session_position >= 0),
    CHECK (outcome IS NULL OR outcome IN ('completed', 'interrupted', 'failed')),
    CHECK (outcome IS NULL OR end_record_id IS NOT NULL),
    CHECK (model IS NULL OR json_valid(model)),
    CHECK (usage IS NULL OR json_valid(usage))
);

CREATE UNIQUE INDEX loops_session_position
    ON domain_loops(session_id, session_position);

-- Deduplicated bounded text referenced from Item Semantic JSON. The hash is
-- computed from the complete Source text. One immutable database policy makes
-- that complete value publish one stable bounded text, so the hash is the
-- single identity and uniqueness constraint. Short or incompressible rows
-- store UTF-8 TEXT; larger compressible rows store a zstd frame as BLOB and
-- are decoded transparently by the public `blobs` view via `blob_text()`.
CREATE TABLE content_blobs (
    id               INTEGER PRIMARY KEY,
    hash             BLOB    NOT NULL UNIQUE,
    text             BLOB    NOT NULL,
    full_bytes       INTEGER NOT NULL,
    estimated_tokens INTEGER NOT NULL
);

CREATE TABLE domain_items (
    id            INTEGER PRIMARY KEY,
    session_id    INTEGER NOT NULL REFERENCES domain_sessions(id) ON DELETE CASCADE,
    source_id     INTEGER NOT NULL REFERENCES trace_sources(id) ON DELETE CASCADE,
    loop_id       INTEGER REFERENCES domain_loops(id) ON DELETE CASCADE,
    loop_position INTEGER,
    occurred_at   INTEGER,
    semantic      TEXT    NOT NULL,
    CHECK (loop_position IS NULL OR loop_id IS NOT NULL),
    CHECK (json_valid(semantic))
);

CREATE UNIQUE INDEX items_loop_position
    ON domain_items(loop_id, loop_position)
    WHERE loop_id IS NOT NULL AND loop_position IS NOT NULL;

-- Relational storage for Item.record_ids. Array order has no semantics.
CREATE TABLE item_records (
    item_id   INTEGER NOT NULL REFERENCES domain_items(id) ON DELETE CASCADE,
    record_id INTEGER NOT NULL REFERENCES trace_records(id),
    PRIMARY KEY(item_id, record_id)
) WITHOUT ROWID;

-- Sparse private evidence used to resolve the optional Session id inside a
-- delegation, subagent activity, or subagent report. It is not a public
-- relation: the domain relationship remains an attribute of Item Semantic.
-- The Runtime-native target is retained because rebuilding the target Source
-- may replace its database-local numeric Session id.
CREATE TABLE item_session_links (
    item_id          INTEGER PRIMARY KEY REFERENCES domain_items(id) ON DELETE CASCADE,
    target_runtime   TEXT NOT NULL,
    target_native_id TEXT NOT NULL,
    json_member      TEXT NOT NULL,
    CHECK (length(target_runtime) BETWEEN 1 AND 64 AND target_runtime GLOB '[a-z]*' AND target_runtime NOT GLOB '*[^a-z0-9_-]*' AND target_runtime <> 'canonical'),
    CHECK (json_member IN ('child_session_id', 'subagent_session_id', 'source_session_id'))
);

-- Resolution triggers use this index while a cold build has deferred the
-- public query indexes. Without it, every newly discovered Session would scan
-- all previously written Item links.
CREATE INDEX item_session_links_target
    ON item_session_links(target_runtime, target_native_id);

CREATE TRIGGER resolve_item_session_links_after_session_insert
AFTER INSERT ON domain_sessions
BEGIN
    UPDATE domain_items
       SET semantic = json_set(
           semantic,
           '$.value.' || (
               SELECT json_member FROM item_session_links WHERE item_id = domain_items.id
           ),
           NEW.id
       )
     WHERE id IN (
         SELECT item_id FROM item_session_links
          WHERE target_runtime = NEW.runtime AND target_native_id = NEW.native_id
     );
END;

CREATE TRIGGER clear_item_session_links_after_session_delete
AFTER DELETE ON domain_sessions
BEGIN
    UPDATE domain_items
       SET semantic = json_remove(
           semantic,
           '$.value.' || (
               SELECT json_member FROM item_session_links WHERE item_id = domain_items.id
           )
       )
     WHERE id IN (
         SELECT item_id FROM item_session_links
          WHERE target_runtime = OLD.runtime AND target_native_id = OLD.native_id
     );
END;

-- Term-oriented FTS5 candidate index rebuilt from pre-tokenized Item semantic
-- text (CJK bigrams, code identifier splits, underscore segments, and words).
-- rowid is items.id.
CREATE VIRTUAL TABLE item_search USING fts5(
    text,
    content = '',
    tokenize = 'unicode61 tokenchars ''_''',
    detail = 'full',
    contentless_delete = 1
);
";

pub(crate) const CREATE_SECONDARY_INDEXES: &str = r"
CREATE INDEX IF NOT EXISTS session_sources_identity_record ON session_sources(identity_record_id);
CREATE INDEX IF NOT EXISTS session_sources_created_at ON session_sources(created_at DESC);
CREATE INDEX IF NOT EXISTS session_sources_working_directory ON session_sources(working_directory);
CREATE INDEX IF NOT EXISTS session_parents_native_target ON session_parents(target_native_id);
CREATE INDEX IF NOT EXISTS session_parents_locator_target ON session_parents(target_locator);
CREATE INDEX IF NOT EXISTS session_parents_record ON session_parents(record_id);
CREATE INDEX IF NOT EXISTS loops_start_record ON domain_loops(start_record_id);
CREATE INDEX IF NOT EXISTS loops_end_record ON domain_loops(end_record_id);
CREATE INDEX IF NOT EXISTS items_session ON domain_items(session_id, occurred_at, id);
-- Within a Session the implicit rowid orders items by their public item_id.
CREATE INDEX IF NOT EXISTS items_session_item_order ON domain_items(session_id);
CREATE INDEX IF NOT EXISTS items_source ON domain_items(source_id, id);
CREATE INDEX IF NOT EXISTS items_loop ON domain_items(loop_id, loop_position, id);
CREATE INDEX IF NOT EXISTS items_role ON domain_items(json_extract(semantic, '$.role'), id);
CREATE INDEX IF NOT EXISTS items_role_occurred ON domain_items(json_extract(semantic, '$.role'), occurred_at, source_id);
CREATE INDEX IF NOT EXISTS items_occurred ON domain_items(occurred_at, id);
CREATE INDEX IF NOT EXISTS items_call_item_id
    ON domain_items(json_extract(semantic, '$.value.call_item_id'))
    WHERE json_extract(semantic, '$.value.call_item_id') IS NOT NULL;
CREATE INDEX IF NOT EXISTS items_tool_name
    ON domain_items(json_extract(semantic, '$.value.tool_name'), occurred_at, id)
    WHERE json_extract(semantic, '$.value.tool_name') IS NOT NULL;
CREATE INDEX IF NOT EXISTS item_records_record ON item_records(record_id);
";

pub(crate) const DROP_SECONDARY_INDEXES: &str = r"
DROP INDEX IF EXISTS session_sources_identity_record;
DROP INDEX IF EXISTS session_sources_created_at;
DROP INDEX IF EXISTS session_sources_working_directory;
DROP INDEX IF EXISTS session_parents_native_target;
DROP INDEX IF EXISTS session_parents_locator_target;
DROP INDEX IF EXISTS session_parents_record;
DROP INDEX IF EXISTS loops_start_record;
DROP INDEX IF EXISTS loops_end_record;
DROP INDEX IF EXISTS items_session;
DROP INDEX IF EXISTS items_session_item_order;
DROP INDEX IF EXISTS items_source;
DROP INDEX IF EXISTS items_loop;
DROP INDEX IF EXISTS items_role;
DROP INDEX IF EXISTS items_role_occurred;
DROP INDEX IF EXISTS items_occurred;
DROP INDEX IF EXISTS items_call_item_id;
DROP INDEX IF EXISTS items_tool_name;
DROP INDEX IF EXISTS item_records_record;
";

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use rusqlite::Connection;

    use super::{CREATE_SCHEMA, CREATE_SECONDARY_INDEXES, STORAGE_FORMAT};

    #[test]
    fn creates_the_format_5_schema() {
        assert_eq!(STORAGE_FORMAT, 5);
        let connection = Connection::open_in_memory().expect("open database");
        connection
            .execute_batch(CREATE_SCHEMA)
            .expect("create schema");
        connection
            .execute_batch(CREATE_SECONDARY_INDEXES)
            .expect("create indexes");

        let tables = connection
            .prepare("SELECT name FROM sqlite_schema WHERE type IN ('table', 'view')")
            .expect("prepare schema query")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query schema")
            .collect::<Result<HashSet<_>, _>>()
            .expect("collect schema");

        for expected in [
            "indexing_policy",
            "trace_sources",
            "trace_records",
            "domain_sessions",
            "session_sources",
            "session_parents",
            "domain_loops",
            "content_blobs",
            "domain_items",
            "item_records",
            "item_session_links",
            "item_search",
        ] {
            assert!(tables.contains(expected), "missing {expected}");
        }
        for removed in [
            "item_search_terms",
            "turns",
            "message_details",
            "tool_call_details",
            "session_stats",
        ] {
            assert!(!tables.contains(removed), "legacy table {removed} survived");
        }

        let item_records_sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'item_records'",
                [],
                |row| row.get(0),
            )
            .expect("read item_records DDL");
        assert!(item_records_sql.contains("WITHOUT ROWID"));

        let item_columns = table_columns(&connection, "domain_items");
        assert_eq!(
            item_columns,
            [
                "id",
                "session_id",
                "source_id",
                "loop_id",
                "loop_position",
                "occurred_at",
                "semantic",
            ]
        );
        assert_eq!(
            table_columns(&connection, "content_blobs"),
            ["id", "hash", "text", "full_bytes", "estimated_tokens"]
        );
        assert_eq!(
            table_columns(&connection, "domain_loops"),
            [
                "id",
                "session_id",
                "source_id",
                "ordinal",
                "session_position",
                "native_id",
                "start_record_id",
                "end_record_id",
                "outcome",
                "model",
                "usage",
            ]
        );

        let role_index: String = connection
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = 'items_role'",
                [],
                |row| row.get(0),
            )
            .expect("read Item role index");
        assert!(role_index.contains("json_extract(semantic, '$.role')"));
    }

    fn table_columns(connection: &Connection, table: &str) -> Vec<String> {
        connection
            .prepare(&format!(
                "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
            ))
            .expect("prepare column query")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query columns")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect columns")
    }

    #[test]
    fn item_session_links_follow_rebuilt_session_ids() {
        let connection = Connection::open_in_memory().expect("open database");
        connection
            .execute_batch(CREATE_SCHEMA)
            .expect("create schema");
        connection
            .execute_batch(
                r#"
                INSERT INTO trace_sources(id, adapter, path)
                VALUES (1, 'codex', '/tmp/parent.jsonl');
                INSERT INTO domain_sessions(id, runtime, native_id)
                VALUES (10, 'codex', 'parent');
                INSERT INTO domain_items(id, session_id, source_id, semantic)
                VALUES (
                    20,
                    10,
                    1,
                    '{"role":"agent.delegation","value":{"has_images":false},"evidence_strength":"structural"}'
                );
                INSERT INTO item_session_links(
                    item_id, target_runtime, target_native_id, json_member)
                VALUES (20, 'codex', 'child', 'child_session_id');
                "#,
            )
            .expect("store unresolved Item Session link");

        assert_eq!(item_child_session_id(&connection), None);

        connection
            .execute(
                "INSERT INTO domain_sessions(id, runtime, native_id)
                 VALUES (30, 'codex', 'child')",
                [],
            )
            .expect("store target Session");
        assert_eq!(item_child_session_id(&connection), Some(30));

        connection
            .execute("DELETE FROM domain_sessions WHERE id = 30", [])
            .expect("remove target Session during rebuild");
        assert_eq!(item_child_session_id(&connection), None);

        connection
            .execute(
                "INSERT INTO domain_sessions(id, runtime, native_id)
                 VALUES (31, 'codex', 'child')",
                [],
            )
            .expect("store rebuilt target Session");
        assert_eq!(item_child_session_id(&connection), Some(31));
    }

    fn item_child_session_id(connection: &Connection) -> Option<i64> {
        connection
            .query_row(
                "SELECT json_extract(semantic, '$.value.child_session_id')
                   FROM domain_items WHERE id = 20",
                [],
                |row| row.get(0),
            )
            .expect("read Item Session link")
    }

    #[test]
    fn role_and_time_ordered_item_queries_use_indexes_without_temp_sort() {
        let connection = Connection::open_in_memory().expect("open database");
        connection
            .execute_batch(CREATE_SCHEMA)
            .expect("create schema");
        connection
            .execute_batch(CREATE_SECONDARY_INDEXES)
            .expect("create indexes");

        let role_plan = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id, occurred_at
                   FROM domain_items
                  WHERE json_extract(semantic, '$.role') = 'agent.tool_call.shell'
                    AND occurred_at >= 1000
                  ORDER BY occurred_at DESC
                  LIMIT 50",
            )
            .expect("prepare role plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query role plan")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect role plan");
        assert!(
            role_plan
                .iter()
                .any(|step| step.contains("items_role_occurred")),
            "expected items_role_occurred in plan: {role_plan:?}"
        );
        assert!(
            !role_plan
                .iter()
                .any(|step| step.contains("USE TEMP B-TREE")),
            "unexpected temp B-tree sort in role plan: {role_plan:?}"
        );

        let time_plan = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id, occurred_at
                   FROM domain_items
                  WHERE occurred_at >= 1000
                  ORDER BY occurred_at DESC
                  LIMIT 50",
            )
            .expect("prepare time plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query time plan")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect time plan");
        assert!(
            time_plan.iter().any(|step| step.contains("items_occurred")),
            "expected items_occurred in plan: {time_plan:?}"
        );
        assert!(
            !time_plan
                .iter()
                .any(|step| step.contains("USE TEMP B-TREE")),
            "unexpected temp B-tree sort in time plan: {time_plan:?}"
        );

        let status_plan = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT json_extract(semantic, '$.role'), source_id
                   FROM domain_items",
            )
            .expect("prepare status role plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query status role plan")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect status role plan");
        assert!(
            status_plan
                .iter()
                .any(|step| step.contains("items_role_occurred")),
            "expected items_role_occurred covering scan for status: {status_plan:?}"
        );
    }

    #[test]
    fn tool_call_name_and_output_link_queries_use_partial_indexes() {
        let connection = Connection::open_in_memory().expect("open database");
        connection
            .execute_batch(CREATE_SCHEMA)
            .expect("create schema");
        connection
            .execute_batch(CREATE_SECONDARY_INDEXES)
            .expect("create indexes");

        for sql in [
            "EXPLAIN QUERY PLAN
             SELECT id
               FROM domain_items
              WHERE json_extract(semantic, '$.value.call_item_id') = 42",
            "EXPLAIN QUERY PLAN
             SELECT id
               FROM domain_items
              WHERE json_extract(semantic, '$.role') = 'tool.output'
                AND json_extract(semantic, '$.value.call_item_id') = 42",
            "EXPLAIN QUERY PLAN
             SELECT c.id, o.id
               FROM domain_items c
               LEFT JOIN domain_items o
                 ON json_extract(o.semantic, '$.value.call_item_id') = +c.id
              WHERE json_extract(c.semantic, '$.role') = 'agent.tool_call.shell'
              ORDER BY c.occurred_at DESC
              LIMIT 50",
        ] {
            let plan = connection
                .prepare(sql)
                .expect("prepare call_item_id plan")
                .query_map([], |row| row.get::<_, String>(3))
                .expect("query call_item_id plan")
                .collect::<Result<Vec<_>, _>>()
                .expect("collect call_item_id plan");
            assert!(
                plan.iter()
                    .any(|step| step.contains("SEARCH") && step.contains("items_call_item_id")),
                "expected SEARCH on items_call_item_id in plan for `{sql}`: {plan:?}"
            );
        }

        let tool_name_plan = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id, occurred_at
                   FROM domain_items
                  WHERE json_extract(semantic, '$.value.tool_name') = 'exec'
                  ORDER BY occurred_at DESC
                  LIMIT 50",
            )
            .expect("prepare tool_name plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query tool_name plan")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect tool_name plan");
        assert!(
            tool_name_plan
                .iter()
                .any(|step| step.contains("items_tool_name")),
            "expected items_tool_name in plan: {tool_name_plan:?}"
        );
        assert!(
            !tool_name_plan
                .iter()
                .any(|step| step.contains("USE TEMP B-TREE")),
            "unexpected temp B-tree sort in tool_name plan: {tool_name_plan:?}"
        );
    }
}
