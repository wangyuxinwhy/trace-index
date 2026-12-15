//! Storage format 6, shaped around the five public domain objects plus text search.
//!
//! Format 6 builds on Format 5 (per-blob `zstd` compression, `WITHOUT ROWID`
//! `item_records`, and term-oriented `item_search`) by adding the contentless
//! FTS5 `tool_call_search(input_text)` candidate index over bounded
//! `agent.tool_call` and `agent.tool_call.shell` inputs together with an
//! `AFTER DELETE ON domain_items` trigger that keeps deletions atomic across
//! every writer and cascade path.

pub(crate) const STORAGE_FORMAT: u32 = 6;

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

-- Term-oriented FTS5 candidate index over bounded, pre-tokenized
-- `agent.tool_call` argument string leaves and `agent.tool_call.shell` command
-- text (excludes `tool_name` and `tool.output`). rowid is items.id.
CREATE VIRTUAL TABLE tool_call_search USING fts5(
    input_text,
    content = '',
    tokenize = 'unicode61 tokenchars ''_''',
    detail = 'full',
    contentless_delete = 1
);

CREATE TRIGGER delete_tool_call_search_after_item_delete
AFTER DELETE ON domain_items
BEGIN
    DELETE FROM tool_call_search WHERE rowid = OLD.id;
END;
";

/// DDL applied during the atomic in-place Format 5 -> 6 migration.
///
/// Kept verbatim with the `tool_call_search` declaration in [`CREATE_SCHEMA`]
/// (verified by unit test) so migrated and freshly created Format 6 databases
/// carry identical virtual table and trigger definitions.
pub(crate) const CREATE_TOOL_CALL_SEARCH: &str = r"CREATE VIRTUAL TABLE tool_call_search USING fts5(
    input_text,
    content = '',
    tokenize = 'unicode61 tokenchars ''_''',
    detail = 'full',
    contentless_delete = 1
);

CREATE TRIGGER delete_tool_call_search_after_item_delete
AFTER DELETE ON domain_items
BEGIN
    DELETE FROM tool_call_search WHERE rowid = OLD.id;
END;";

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
-- Narrow covering index for Runtime/Session-scoped role and tool aggregations
-- without reading fat `semantic` JSON rows from `domain_items`.
CREATE INDEX IF NOT EXISTS items_session_role_tool
    ON domain_items(
        session_id,
        json_extract(semantic, '$.role'),
        json_extract(semantic, '$.value.tool_name'),
        occurred_at
    );
CREATE INDEX IF NOT EXISTS items_source ON domain_items(source_id, id);
CREATE INDEX IF NOT EXISTS items_loop ON domain_items(loop_id, loop_position, id);
CREATE INDEX IF NOT EXISTS items_role ON domain_items(json_extract(semantic, '$.role'), id);
CREATE INDEX IF NOT EXISTS items_role_occurred ON domain_items(json_extract(semantic, '$.role'), occurred_at, source_id);
CREATE INDEX IF NOT EXISTS items_occurred ON domain_items(occurred_at, id);
-- Covering partial index for tool-call -> tool.output lookups and failure
-- aggregations. `$.role` adds no selectivity (only `tool.output` carries
-- `call_item_id`), but including it keeps natural SQL with
-- `json_extract(o.semantic, '$.role') = 'tool.output'` index-covered with zero
-- table lookups; placing `id` before `failed`/`exit_code` preserves
-- `ORDER BY out.item_id DESC` without a temp B-tree sort.
CREATE INDEX IF NOT EXISTS items_call_item_id
    ON domain_items(
        json_extract(semantic, '$.value.call_item_id'),
        json_extract(semantic, '$.role'),
        id,
        json_extract(semantic, '$.value.failed'),
        json_extract(semantic, '$.value.exit_code')
    )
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
DROP INDEX IF EXISTS items_session_role_tool;
DROP INDEX IF EXISTS items_source;
DROP INDEX IF EXISTS items_loop;
DROP INDEX IF EXISTS items_role;
DROP INDEX IF EXISTS items_role_occurred;
DROP INDEX IF EXISTS items_occurred;
DROP INDEX IF EXISTS items_call_item_id;
DROP INDEX IF EXISTS items_tool_name;
DROP INDEX IF EXISTS item_records_record;
";

/// Every secondary query index declared in [`CREATE_SECONDARY_INDEXES`].
///
/// Used by write-open schema maintenance to verify existing Format 6 databases
/// without acquiring a write lock on the steady-state fast path.
pub(crate) const SECONDARY_INDEX_NAMES: &[&str] = &[
    "session_sources_identity_record",
    "session_sources_created_at",
    "session_sources_working_directory",
    "session_parents_native_target",
    "session_parents_locator_target",
    "session_parents_record",
    "loops_start_record",
    "loops_end_record",
    "items_session",
    "items_session_item_order",
    "items_session_role_tool",
    "items_source",
    "items_loop",
    "items_role",
    "items_role_occurred",
    "items_occurred",
    "items_call_item_id",
    "items_tool_name",
    "item_records_record",
];

/// Reports whether an existing secondary index carries an older
/// definition that must be dropped and recreated in place.
pub(crate) fn secondary_index_needs_upgrade(name: &str, existing_sql: &str) -> bool {
    match name {
        "items_call_item_id" => {
            let has_id_column = existing_sql
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .any(|token| token == "id");
            !has_id_column
                || !existing_sql.contains("'$.role'")
                || !existing_sql.contains("'$.value.failed'")
                || !existing_sql.contains("'$.value.exit_code'")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use rusqlite::Connection;

    use super::{
        CREATE_SCHEMA, CREATE_SECONDARY_INDEXES, CREATE_TOOL_CALL_SEARCH, DROP_SECONDARY_INDEXES,
        SECONDARY_INDEX_NAMES, STORAGE_FORMAT, secondary_index_needs_upgrade,
    };
    use crate::storage::public_schema::recreate_public_views;

    const EXPECTED_SCHEMA_TABLES: &[&str] = &[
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
        "tool_call_search",
    ];

    #[test]
    fn creates_the_format_6_schema() {
        assert_eq!(STORAGE_FORMAT, 6);
        assert!(
            CREATE_SCHEMA.contains(CREATE_TOOL_CALL_SEARCH),
            "CREATE_TOOL_CALL_SEARCH must match CREATE_SCHEMA verbatim"
        );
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

        for &expected in EXPECTED_SCHEMA_TABLES {
            assert!(tables.contains(expected), "missing {expected}");
        }
        assert!(
            connection
                .prepare("SELECT 1 FROM sqlite_schema WHERE type = 'trigger' AND name = 'delete_tool_call_search_after_item_delete'")
                .expect("prepare trigger check")
                .exists([])
                .expect("check trigger"),
            "missing tool_call_search delete trigger"
        );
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

    #[test]
    fn secondary_index_registry_matches_create_and_drop_ddl() {
        let created: Vec<&str> = CREATE_SECONDARY_INDEXES
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("CREATE INDEX IF NOT EXISTS ")?;
                rest.split_whitespace().next()
            })
            .collect();
        let dropped: Vec<&str> = DROP_SECONDARY_INDEXES
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("DROP INDEX IF EXISTS ")?;
                rest.strip_suffix(';')
            })
            .collect();
        assert_eq!(created, SECONDARY_INDEX_NAMES);
        assert_eq!(dropped, SECONDARY_INDEX_NAMES);

        assert!(secondary_index_needs_upgrade(
            "items_call_item_id",
            "CREATE INDEX items_call_item_id ON domain_items(json_extract(semantic, '$.value.call_item_id')) WHERE json_extract(semantic, '$.value.call_item_id') IS NOT NULL"
        ));
        assert!(!secondary_index_needs_upgrade(
            "items_call_item_id",
            "CREATE INDEX items_call_item_id ON domain_items(json_extract(semantic, '$.value.call_item_id'), json_extract(semantic, '$.role'), id, json_extract(semantic, '$.value.failed'), json_extract(semantic, '$.value.exit_code')) WHERE json_extract(semantic, '$.value.call_item_id') IS NOT NULL"
        ));
        assert!(!secondary_index_needs_upgrade(
            "items_role",
            "CREATE INDEX items_role ON domain_items(json_extract(semantic, '$.role'), id)"
        ));
    }

    fn explain_plan(connection: &Connection, sql: &str) -> Vec<String> {
        connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("prepare explain query plan")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query explain query plan")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect explain query plan")
    }

    fn open_schema_with_realistic_stats() -> Connection {
        let connection = Connection::open_in_memory().expect("open database");
        crate::storage::db::register_query_functions(&connection, STORAGE_FORMAT)
            .expect("register query functions");
        connection
            .execute_batch(CREATE_SCHEMA)
            .expect("create schema");
        recreate_public_views(&connection).expect("create public views");
        connection
            .execute_batch(CREATE_SECONDARY_INDEXES)
            .expect("create indexes");
        // Seed sqlite_stat1 with exact ANALYZE measurements from a real
        // 5.07 GiB / 2.66M-item multi-runtime corpus (~531 items/session).
        connection
            .execute_batch(
                "ANALYZE;
                 INSERT INTO sqlite_stat1 VALUES ('domain_sessions', 'sqlite_autoindex_domain_sessions_1', '5900 1475 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_call_item_id', '819348 1 1 1 1 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_loop', '2662575 42 1 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_loop_position', '2644097 41 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_occurred', '2662575 2 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_role', '2662575 156623 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_role_occurred', '2662575 156623 1 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_session', '2662575 531 2 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_session_item_order', '2662575 531');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_session_role_tool', '2662575 531 71 61 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_source', '2662575 531 1');
                 INSERT INTO sqlite_stat1 VALUES ('domain_items', 'items_tool_name', '810404 5263 1 1');
                 ANALYZE sqlite_master;",
            )
            .expect("seed realistic sqlite_stat1");
        connection
    }

    #[test]
    fn runtime_scoped_tool_and_role_queries_use_narrow_covering_indexes() {
        let connection = open_schema_with_realistic_stats();

        // 1. Runtime-scoped (session_id, role) query uses COVERING INDEX on
        //    items_session_role_tool even for non-tool roles (full index).
        let role_count_plan = explain_plan(
            &connection,
            "SELECT COUNT(*)
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') = 'agent.message'",
        );
        assert!(
            role_count_plan.iter().any(
                |step| step.contains("USING COVERING INDEX sqlite_autoindex_domain_sessions_1")
            ),
            "expected covering runtime lookup on sessions: {role_count_plan:?}"
        );
        assert!(
            role_count_plan
                .iter()
                .any(|step| step.contains("USING COVERING INDEX items_session_role_tool")),
            "expected covering items_session_role_tool for (session_id, role): {role_count_plan:?}"
        );

        // 2. Runtime-scoped tool call projection and GROUP BY without SELECT-list
        //    json_extract use USING COVERING INDEX items_session_role_tool (0 table lookups).
        for sql in [
            "SELECT s.runtime,
                    c.session_id,
                    json_extract(c.semantic, '$.role'),
                    json_extract(c.semantic, '$.value.tool_name'),
                    c.occurred_at
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')",
            "SELECT COUNT(*), MAX(c.occurred_at)
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
              GROUP BY s.runtime,
                       json_extract(c.semantic, '$.role'),
                       json_extract(c.semantic, '$.value.tool_name')",
        ] {
            let plan = explain_plan(&connection, sql);
            assert!(
                plan.iter()
                    .any(|step| step.contains("USING COVERING INDEX items_session_role_tool")),
                "expected COVERING INDEX items_session_role_tool for `{sql}`: {plan:?}"
            );
            assert!(
                !plan.iter().any(|step| step.contains("items_role ")),
                "must not fall back to global items_role scan: {plan:?}"
            );
        }
    }

    #[test]
    fn natural_sql_tool_aggregations_drive_from_sessions_and_covering_indexes() {
        let connection = open_schema_with_realistic_stats();

        // Plain natural SQL GROUP BY (no CROSS JOIN) drives from sessions ->
        // items_session_role_tool (never global items_role or SCAN domain_items).
        let natural_group_plan = explain_plan(
            &connection,
            "SELECT s.runtime,
                    json_extract(c.semantic, '$.role') AS call_role,
                    json_extract(c.semantic, '$.value.tool_name') AS tool_name,
                    COUNT(*) AS calls,
                    COUNT(DISTINCT c.session_id) AS sessions,
                    MAX(c.occurred_at) AS last_occurred_at
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
              GROUP BY s.runtime, call_role, tool_name",
        );
        assert!(
            natural_group_plan.iter().any(
                |step| step.contains("USING COVERING INDEX sqlite_autoindex_domain_sessions_1")
            ),
            "expected sessions runtime index first: {natural_group_plan:?}"
        );
        assert!(
            natural_group_plan
                .iter()
                .any(|step| step.contains("SEARCH") && step.contains("items_session_role_tool")),
            "expected items_session_role_tool seek: {natural_group_plan:?}"
        );
        assert!(
            !natural_group_plan
                .iter()
                .any(|step| step.contains("items_role ")),
            "must not scan global items_role: {natural_group_plan:?}"
        );

        // Plain natural SQL with LEFT JOIN items o (... = +c.item_id) for
        // failure/exit-code aggregation seeks items_session_role_tool and
        // items_call_item_id cleanly.
        let join_group_plan = explain_plan(
            &connection,
            "SELECT s.runtime,
                    json_extract(c.semantic, '$.role') AS call_role,
                    json_extract(c.semantic, '$.value.tool_name') AS tool_name,
                    COUNT(*) AS calls,
                    COUNT(DISTINCT c.session_id) AS sessions,
                    SUM(CASE WHEN json_extract(o.semantic, '$.value.failed') = 1
                               OR json_extract(o.semantic, '$.value.exit_code') <> 0
                             THEN 1 ELSE 0 END) AS failed_calls,
                    MAX(c.occurred_at) AS last_occurred_at
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
               LEFT JOIN items o
                 ON json_extract(o.semantic, '$.role') = 'tool.output'
                AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
              GROUP BY s.runtime, call_role, tool_name",
        );
        assert!(
            join_group_plan
                .iter()
                .any(|step| step.contains("SEARCH") && step.contains("items_session_role_tool")),
            "expected items_session_role_tool seek in join aggregation: {join_group_plan:?}"
        );
        assert!(
            join_group_plan
                .iter()
                .any(|step| step.contains("SEARCH") && step.contains("items_call_item_id")),
            "expected items_call_item_id seek in join aggregation: {join_group_plan:?}"
        );
        assert!(
            !join_group_plan
                .iter()
                .any(|step| step.contains("items_role ")),
            "must not fall back to items_role: {join_group_plan:?}"
        );
    }

    #[test]
    fn materialized_tool_usage_projection_uses_covering_indexes_for_single_and_all_runtimes() {
        let connection = open_schema_with_realistic_stats();

        // Covering MATERIALIZED projection before GROUP BY (with outcome
        // coverage columns) achieves USING COVERING INDEX items_session_role_tool
        // and SEARCH items_call_item_id on both runtime-scoped and all-runtime runs.
        for filter in ["WHERE s.runtime = 'pi' AND ", "WHERE "] {
            let mat_plan = explain_plan(
                &connection,
                &format!(
                    "WITH rows AS MATERIALIZED (
                         SELECT s.runtime,
                                c.session_id,
                                json_extract(c.semantic, '$.role') AS call_role,
                                json_extract(c.semantic, '$.value.tool_name') AS tool_name,
                                c.occurred_at,
                                CASE WHEN o.item_id IS NOT NULL THEN 1 ELSE 0 END AS has_output,
                                CASE WHEN json_extract(o.semantic, '$.value.failed') IS NOT NULL
                                       OR json_extract(o.semantic, '$.value.exit_code') IS NOT NULL
                                     THEN 1 ELSE 0 END AS outcome_reported,
                                CASE WHEN json_extract(o.semantic, '$.value.failed') = 1
                                       OR json_extract(o.semantic, '$.value.exit_code') <> 0
                                     THEN 1 ELSE 0 END AS is_failed
                           FROM sessions s
                           JOIN items c ON c.session_id = s.session_id
                           LEFT JOIN items o
                             ON json_extract(o.semantic, '$.role') = 'tool.output'
                            AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
                          {filter}json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
                     )
                     SELECT runtime, call_role, tool_name,
                            COUNT(*) AS calls,
                            COUNT(DISTINCT session_id) AS sessions,
                            SUM(has_output) AS calls_with_output,
                            SUM(outcome_reported) AS outcomes_reported,
                            SUM(is_failed) AS failed_calls,
                            MAX(occurred_at) AS last_occurred_at
                       FROM rows
                      GROUP BY runtime, call_role, tool_name"
                ),
            );
            assert!(
                mat_plan
                    .iter()
                    .any(|step| step.contains("USING COVERING INDEX items_session_role_tool")),
                "expected COVERING INDEX items_session_role_tool ({filter}): {mat_plan:?}"
            );
            assert!(
                mat_plan
                    .iter()
                    .any(|step| step.contains("SEARCH") && step.contains("items_call_item_id")),
                "expected SEARCH items_call_item_id ({filter}): {mat_plan:?}"
            );
        }
    }

    #[test]
    fn items_call_item_id_covers_role_failed_and_exit_code_and_documents_unary_plus_affinity() {
        let connection = open_schema_with_realistic_stats();

        // Direct lookup, INNER JOIN, and LEFT JOIN projecting item_id all report
        // USING COVERING INDEX items_call_item_id.
        for sql in [
            "SELECT json_extract(semantic, '$.value.failed'),
                    json_extract(semantic, '$.value.exit_code')
               FROM items
              WHERE json_extract(semantic, '$.role') = 'tool.output'
                AND json_extract(semantic, '$.value.call_item_id') = 42",
            "SELECT c.item_id,
                    json_extract(o.semantic, '$.value.failed'),
                    json_extract(o.semantic, '$.value.exit_code')
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
               JOIN items o
                 ON json_extract(o.semantic, '$.role') = 'tool.output'
                AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')",
            "SELECT c.item_id, o.item_id
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
               LEFT JOIN items o
                 ON json_extract(o.semantic, '$.role') = 'tool.output'
                AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')",
        ] {
            let plan = explain_plan(&connection, sql);
            assert!(
                plan.iter()
                    .any(|step| step.contains("USING COVERING INDEX items_call_item_id")),
                "expected COVERING INDEX items_call_item_id for `{sql}`: {plan:?}"
            );
        }

        // On LEFT JOIN projecting failed/exit_code, SQLite emits an IfNullRow
        // fallback branch so EXPLAIN QUERY PLAN omits the word COVERING, while
        // the VDBE bytecode reads both columns straight from the
        // items_call_item_id index cursor with zero table lookup on matched rows.
        let left_join_sql = "SELECT c.item_id,
                    json_extract(o.semantic, '$.value.failed'),
                    json_extract(o.semantic, '$.value.exit_code')
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
               LEFT JOIN items o
                 ON json_extract(o.semantic, '$.role') = 'tool.output'
                AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')";
        let left_join_plan = explain_plan(&connection, left_join_sql);
        assert!(
            left_join_plan
                .iter()
                .any(|step| step.contains("USING COVERING INDEX items_session_role_tool")),
            "expected COVERING INDEX items_session_role_tool: {left_join_plan:?}"
        );
        assert!(
            left_join_plan
                .iter()
                .any(|step| step.contains("SEARCH") && step.contains("items_call_item_id")),
            "expected SEARCH items_call_item_id on LEFT JOIN: {left_join_plan:?}"
        );
        let opcodes: Vec<(String, i64, i64)> = connection
            .prepare(&format!("EXPLAIN {left_join_sql}"))
            .expect("prepare explain bytecode")
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get(2)?, row.get(3)?))
            })
            .expect("query explain bytecode")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect explain bytecode");
        // Find Column reads for failed (col 3) and exit_code (col 4) from items_call_item_id.
        let call_index_reads = opcodes
            .iter()
            .filter(|(op, _, col)| op == "Column" && (*col == 3 || *col == 4))
            .count();
        assert!(
            call_index_reads >= 2,
            "expected VDBE Column reads of failed/exit_code from items_call_item_id: {opcodes:?}"
        );

        // Without unary `+`, SQLite applies INTEGER affinity from c.item_id to
        // the `=` comparison, which does not match the NONE-affinity expression
        // index on json_extract(o.semantic, '$.value.call_item_id'). Keep this
        // invariant tested so callers and templates preserve `= +c.item_id`.
        let without_plus_plan = explain_plan(
            &connection,
            "SELECT c.item_id, o.item_id
               FROM sessions s
               JOIN items c ON c.session_id = s.session_id
               LEFT JOIN items o
                 ON json_extract(o.semantic, '$.role') = 'tool.output'
                AND json_extract(o.semantic, '$.value.call_item_id') = c.item_id
              WHERE s.runtime = 'pi'
                AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')",
        );
        assert!(
            !without_plus_plan
                .iter()
                .any(|step| step.contains("SEARCH") && step.contains("items_call_item_id")),
            "unexpected items_call_item_id seek without unary + (update docs if SQLite changed): {without_plus_plan:?}"
        );
    }

    fn tool_call_match_count(connection: &Connection, expr: &str) -> i64 {
        connection
            .query_row(
                "SELECT COUNT(*) FROM tool_call_search WHERE tool_call_search MATCH ?1",
                [expr],
                |row| row.get(0),
            )
            .expect("count tool_call_search matches")
    }

    #[test]
    fn tool_call_search_after_delete_trigger_handles_direct_cascade_and_rowid_reuse() {
        let connection = Connection::open_in_memory().expect("open database");
        connection
            .execute_batch(CREATE_SCHEMA)
            .expect("create schema");
        connection
            .execute_batch(
                r#"
                INSERT INTO trace_sources(id, adapter, path) VALUES (1, 'codex', '/tmp/s.jsonl');
                INSERT INTO trace_records(id, source_id, seq, byte_offset, byte_length, raw_hash, parse_status)
                VALUES (1, 1, 0, 0, 10, 'h', 'ok');
                INSERT INTO domain_sessions(id, runtime, native_id) VALUES (10, 'codex', 'sess');
                INSERT INTO domain_loops(id, session_id, source_id, ordinal, session_position, start_record_id)
                VALUES (100, 10, 1, 0, 0, 1);
                INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, semantic) VALUES
                    (1, 10, 1, 100, 0, '{"role":"human.request","value":{"has_images":false},"evidence_strength":"structural"}'),
                    (2, 10, 1, 100, 1, '{"role":"agent.tool_call","value":{"tool_name":"read","arguments":{"path":"SKILL.md"}},"evidence_strength":"structural"}'),
                    (3, 10, 1, 100, 2, '{"role":"agent.tool_call.shell","value":{"tool_name":"bash","shell_fragments":[]},"evidence_strength":"structural"}');
                INSERT INTO tool_call_search(rowid, input_text) VALUES
                    (2, 'skill md'),
                    (3, '智能 能体 体使 使用');
                "#,
            )
            .expect("seed items");

        // Deleting a non-tool-call row (absent from tool_call_search) succeeds cleanly.
        connection
            .execute("DELETE FROM domain_items WHERE id = 1", [])
            .expect("delete non-indexed item");
        assert_eq!(tool_call_match_count(&connection, "\"skill\""), 1);

        // CJK 3+ char phrase match + non-zero bm25() work under detail='full'.
        let (cjk_rowid, score): (i64, f64) = connection
            .query_row(
                "SELECT rowid, bm25(tool_call_search) FROM tool_call_search
                  WHERE tool_call_search MATCH '\"智能 能体 体使 使用\"'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("query CJK phrase and bm25");
        assert_eq!(cjk_rowid, 3);
        assert!(score != 0.0, "expected non-zero bm25 score, got {score}");

        // Direct delete removes row 2 and permits clean rowid reuse without stale tokens.
        connection
            .execute("DELETE FROM domain_items WHERE id = 2", [])
            .expect("delete indexed item");
        assert_eq!(tool_call_match_count(&connection, "\"skill\""), 0);

        connection
            .execute_batch(
                r#"
                INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, semantic)
                VALUES (2, 10, 1, 100, 1, '{"role":"agent.tool_call","value":{"tool_name":"read","arguments":{"path":"README.md"}},"evidence_strength":"structural"}');
                INSERT INTO tool_call_search(rowid, input_text) VALUES (2, 'readme md');
                "#,
            )
            .expect("reuse deleted rowid");
        assert_eq!(tool_call_match_count(&connection, "\"skill\""), 0);
        assert_eq!(tool_call_match_count(&connection, "\"readme\""), 1);

        // ON DELETE CASCADE from domain_loops fires AFTER DELETE ON domain_items.
        connection
            .execute("DELETE FROM domain_loops WHERE id = 100", [])
            .expect("cascade delete loop");
        assert_eq!(tool_call_match_count(&connection, "\"readme\""), 0);
        assert_eq!(tool_call_match_count(&connection, "\"智能 能体\""), 0);

        connection
            .execute(
                "INSERT INTO tool_call_search(tool_call_search) VALUES('integrity-check')",
                [],
            )
            .expect("tool_call_search integrity-check");
    }
}
