use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use super::blob::decode_blob_text;
use super::public_schema::{recreate_public_views, validate_public_relations};
use super::regex::register_regex_functions;
use super::schema::{
    CREATE_SCHEMA, CREATE_SECONDARY_INDEXES, CREATE_TOOL_CALL_SEARCH, DROP_SECONDARY_INDEXES,
    SECONDARY_INDEX_NAMES, STORAGE_FORMAT, secondary_index_needs_upgrade,
};
use super::search::{extract_tool_call_search_text, make_term_search_query};
use super::snippet::extract_search_snippet;

const HEX_DIGITS: &[u8; 16] = b"0123456789ABCDEF";

/// Page size for databases this build creates. It was selected from corpus
/// benchmarks that balanced large JSON values against repeated scans. Changing
/// it requires a new storage format and a fresh benchmark.
const DEFAULT_PAGE_SIZE: u32 = 16_384;

/// Page cache per connection, as negative KiB.
///
/// Stated in KiB rather than pages because `cache_size` counts *pages*: the
/// default 2,000 meant 8 MB while pages were 4K and would have silently become
/// 32 MB when [`DEFAULT_PAGE_SIZE`] changed. The budget is deliberately the
/// same 8 MB it has always effectively been. Raising it was measured and
/// rejected — 8 MB and 256 MB ran within noise on every read shape tried,
/// because a `query run` process starts with an empty cache and exits before
/// filling it, while the OS page cache is what actually persists between
/// invocations and is far larger. The write path no longer wants a big cache
/// either: the random-order index insert that did want one was removed when
/// Secondary indexes are deferred during a cold bulk build.
const PAGE_CACHE_KIB: u32 = 8_192;

/// Bounded per-index row sample budget for `PRAGMA optimize(0x10002)`.
///
/// Follows `SQLite`'s recommended `analysis_limit` (400 rows per index): runs
/// in ~2.8 s once on a 4.2 GiB / 2.3M-item index, turns `0.16 ms` no-ops on
/// steady-state incremental syncs, and supplies `sqlite_stat1` selectivity so
/// multi-way joins on `items` pick `items_call_item_id` instead of nested scans.
const QUERY_PLANNER_ANALYSIS_LIMIT: u32 = 400;

pub struct Store {
    connection: Connection,
    path: PathBuf,
}

/// Incremental-indexing bookkeeping for one source file.
///
/// This is synchronization state, not the public Source domain object.
#[derive(Debug, Clone)]
pub(crate) struct SourceState {
    pub id: i64,
    pub adapter: String,
    pub adapter_revision: u32,
    pub projection_revision: u32,
    pub file_size: u64,
    pub modified_ns: i64,
    pub indexed_bytes: u64,
    pub indexed_lines: u64,
    pub indexed_fingerprint: String,
    pub complete: bool,
}

/// Database-wide policy that determines which Source bytes become indexed
/// facts. It is persisted because changing either limit without rebuilding
/// every Source would make one index internally inconsistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct IndexingPolicy {
    pub max_indexed_record_bytes: usize,
    pub max_published_text_bytes: usize,
}

impl std::fmt::Display for IndexingPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{{max_indexed_record_bytes={}, max_published_text_bytes={}}}",
            self.max_indexed_record_bytes, self.max_published_text_bytes
        )
    }
}

impl Store {
    /// Opens an index database and initializes its schema when necessary.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent directory or database cannot be opened,
    /// `SQLite` configuration fails, or the on-disk storage format does not match.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory {}", parent.display())
            })?;
        }

        let is_new = !path.exists();
        let connection = Connection::open(path)
            .with_context(|| format!("failed to open SQLite database {}", path.display()))?;
        connection
            .busy_timeout(Duration::from_secs(30))
            .context("failed to set SQLite busy timeout")?;
        // `page_size` must precede both the write-ahead log and the first table:
        // SQLite ignores it once a page has been written, and in WAL mode it
        // cannot change at all. It therefore only ever takes effect on a
        // database this build creates, which is the whole contract — a page size
        // is chosen once and lives with the file. Changing it later would mean
        // reindexing, the same answer `initialize_schema` already gives when the
        // storage format moves.
        connection
            .execute_batch(&format!(
                "PRAGMA page_size = {DEFAULT_PAGE_SIZE};
                 PRAGMA foreign_keys = ON;
                 PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -{PAGE_CACHE_KIB};"
            ))
            .context("failed to configure SQLite")?;
        register_query_functions(&connection, STORAGE_FORMAT)?;

        let mut store = Self {
            connection,
            path: PathBuf::from(path),
        };
        store.initialize_schema()?;
        if is_new {
            set_owner_only_permissions(path)?;
        }
        super::metadata::attach_query(store.connection(), None)?;
        Ok(store)
    }

    /// Opens an existing index without requesting write access.
    ///
    /// Reading while `index sync` writes is supported and is the reason the
    /// index runs in WAL mode: a reader sees the snapshot that existed when it
    /// started, and neither side blocks the other. An earlier revision refused
    /// to open whenever the write-ahead log was non-empty, which is precisely
    /// when a writer is active, so it discarded the one property WAL was chosen
    /// for and left a long index run unobservable through this tool.
    ///
    /// # Errors
    ///
    /// Returns an error when the database cannot be opened read-only, its
    /// configuration cannot be applied, or its storage format does not match.
    #[cfg(test)]
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let store = Self::open_read_only_without_metadata(path)?;
        super::metadata::attach_query(store.connection(), None)?;
        Ok(store)
    }

    /// Opens an existing index read-only without attaching `session_metadata`.
    ///
    /// Callers that execute user SQL attach the configured metadata database
    /// immediately afterward so metadata failures keep their own error context
    /// and non-SQL commands skip temp-view DDL.
    pub(crate) fn open_read_only_without_metadata(path: &Path) -> Result<Self> {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("failed to canonicalize database {}", path.display()))?;
        let uri = read_only_database_uri(&canonical)?;
        let connection = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|error| {
            let context = explain_read_only_open_failure(&canonical, Some(&error));
            anyhow::Error::new(error).context(context)
        })?;
        connection
            .busy_timeout(Duration::from_secs(30))
            .context("failed to set SQLite busy timeout")?;
        connection
            .execute_batch(&format!(
                "PRAGMA foreign_keys = ON;
                 PRAGMA query_only = ON;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA cache_size = -{PAGE_CACHE_KIB};"
            ))
            .map_err(|error| {
                let context = explain_read_only_configure_failure(&canonical, &error);
                anyhow::Error::new(error).context(context)
            })?;
        let store = Self {
            connection,
            path: canonical,
        };
        let version = store.storage_format()?;
        register_query_functions(&store.connection, version)?;
        store.validate_schema()?;
        store.connect_public_virtual_tables(version)?;
        Ok(store)
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub(crate) fn connection_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn source_state(&self, path: &str) -> Result<Option<SourceState>> {
        source_state(&self.connection, path)
    }

    /// Loads every persisted Source checkpoint in a single sequential scan so
    /// multi-file syncs and reconciles skip unchanged Sources in O(1) without
    /// issuing one `SQLite` lookup per discovered file.
    pub(crate) fn load_all_source_states(&self) -> Result<HashMap<String, SourceState>> {
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT path, id, adapter, file_size, modified_ns, indexed_bytes, indexed_lines,
                        indexed_fingerprint, status = 'complete', adapter_revision,
                        projection_revision
                   FROM trace_sources",
            )
            .context("failed to prepare bulk source state query")?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    SourceState {
                        id: row.get(1)?,
                        adapter: row.get(2)?,
                        adapter_revision: row.get(9)?,
                        projection_revision: row.get(10)?,
                        file_size: from_sql_u64(row.get(3)?)?,
                        modified_ns: row.get(4)?,
                        indexed_bytes: from_sql_u64(row.get(5)?)?,
                        indexed_lines: from_sql_u64(row.get(6)?)?,
                        indexed_fingerprint: row.get(7)?,
                        complete: row.get(8)?,
                    },
                ))
            })
            .context("failed to query bulk source states")?;
        let mut states = HashMap::new();
        for row in rows {
            let (path, state) = row.context("failed to read bulk source state")?;
            states.insert(path, state);
        }
        Ok(states)
    }

    pub(crate) fn is_empty(&self) -> Result<bool> {
        self.connection
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM trace_sources)",
                [],
                |row| row.get(0),
            )
            .context("failed to inspect whether the index is empty")
    }

    /// Establishes the policy for an empty index or verifies the immutable
    /// policy of an index that already contains Sources.
    ///
    /// # Errors
    ///
    /// Returns an error when stored limits are invalid or a non-empty index was
    /// built with a different policy.
    pub(crate) fn ensure_indexing_policy(&mut self, requested: IndexingPolicy) -> Result<()> {
        let stored = self.indexing_policy()?;
        if stored == Some(requested) {
            return Ok(());
        }
        if !self.is_empty()? {
            let stored = stored.map_or_else(
                || "unknown (policy metadata is missing)".to_owned(),
                |policy| policy.to_string(),
            );
            bail!(
                "indexing policy mismatch for {}: stored {stored}, requested {requested}; \
                 create a new index database and reindex every Source",
                self.path.display()
            );
        }
        self.connection
            .execute(
                "INSERT INTO indexing_policy(
                     singleton, max_indexed_record_bytes, max_published_text_bytes
                 ) VALUES (1, ?1, ?2)
                 ON CONFLICT(singleton) DO UPDATE SET
                     max_indexed_record_bytes = excluded.max_indexed_record_bytes,
                     max_published_text_bytes = excluded.max_published_text_bytes",
                rusqlite::params![
                    to_sql_i64(
                        u64::try_from(requested.max_indexed_record_bytes)?,
                        "maximum indexed Record bytes"
                    )?,
                    to_sql_i64(
                        u64::try_from(requested.max_published_text_bytes)?,
                        "maximum published text bytes"
                    )?,
                ],
            )
            .context("failed to persist indexing policy")?;
        Ok(())
    }

    pub(crate) fn indexing_policy(&self) -> Result<Option<IndexingPolicy>> {
        let stored = self
            .connection
            .query_row(
                "SELECT max_indexed_record_bytes, max_published_text_bytes
                   FROM indexing_policy
                  WHERE singleton = 1",
                [],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .context("failed to read indexing policy")?;
        stored
            .map(|(max_record, max_text)| {
                Ok(IndexingPolicy {
                    max_indexed_record_bytes: usize::try_from(max_record)
                        .context("stored maximum indexed Record bytes is invalid")?,
                    max_published_text_bytes: usize::try_from(max_text)
                        .context("stored maximum published text bytes is invalid")?,
                })
            })
            .transpose()
    }

    pub(crate) fn drop_secondary_indexes(&mut self) -> Result<()> {
        self.connection
            .execute_batch(DROP_SECONDARY_INDEXES)
            .context("failed to defer secondary indexes")
    }

    pub(crate) fn create_secondary_indexes(&mut self) -> Result<()> {
        self.connection
            .execute_batch(CREATE_SECONDARY_INDEXES)
            .context("failed to create secondary indexes")
    }

    pub(crate) fn has_query_planner_stats(&self) -> Result<bool> {
        let exists: Option<i64> = self
            .connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_stat1'",
                [],
                |row| row.get(0),
            )
            .optional()
            .context("failed to inspect SQLite query planner statistics")?;
        Ok(exists.is_some())
    }

    /// Runs `SQLite`'s bounded `PRAGMA optimize(0x10002)` on steady-state
    /// incremental syncs to refresh tables that grew substantially with
    /// sub-millisecond no-op cost when nothing changed.
    pub(crate) fn optimize_query_planner(&mut self) -> Result<()> {
        self.connection
            .execute_batch(&format!(
                "PRAGMA analysis_limit = {QUERY_PLANNER_ANALYSIS_LIMIT};
                 PRAGMA optimize(0x10002);
                 PRAGMA analysis_limit = 0;"
            ))
            .context("failed to refresh SQLite query planner statistics")
    }

    /// Runs an exact `ANALYZE` on `domain_sessions` and `domain_items` after a
    /// cold build or secondary-index upgrade, followed by bounded
    /// `PRAGMA optimize(0x10002)` for the remaining tables.
    ///
    /// Exact `ANALYZE` prevents `analysis_limit` from underestimating
    /// low-cardinality `items_role` and `domain_sessions` fan-out so
    /// multi-runtime joins pick `items_session_role_tool`, while steady-state
    /// incremental syncs keep using bounded [`Self::optimize_query_planner`].
    pub(crate) fn analyze_domain_query_planner(&mut self) -> Result<()> {
        self.connection
            .execute_batch(&format!(
                "PRAGMA analysis_limit = 0;
                 ANALYZE domain_sessions;
                 ANALYZE domain_items;
                 PRAGMA analysis_limit = {QUERY_PLANNER_ANALYSIS_LIMIT};
                 PRAGMA optimize(0x10002);
                 PRAGMA analysis_limit = 0;"
            ))
            .context("failed to analyze domain tables for SQLite query planner")
    }

    /// Ensures every secondary query index exists with its current covering
    /// definition on an existing database.
    ///
    /// Already-current databases return after a read-only `sqlite_schema` check
    /// without acquiring a write lock. When an index is missing (interrupted
    /// cold build or newly added index) or carries a narrower pre-upgrade
    /// definition (such as the older 1-column `items_call_item_id`), the
    /// upgrade runs atomically under an `IMMEDIATE` transaction, prints a
    /// stderr progress notice on non-empty databases, and runs exact domain
    /// `ANALYZE` so `sqlite_stat1` reflects the new indexes immediately.
    fn ensure_secondary_indexes(&mut self) -> Result<()> {
        if !secondary_indexes_need_maintenance(&self.connection)? {
            return Ok(());
        }

        let non_empty = !self.is_empty()?;
        let started = Instant::now();
        let mut announced = false;
        let mut changed = false;
        {
            let transaction = self
                .connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .context("failed to start secondary index maintenance transaction")?;
            let existing = existing_secondary_indexes(&transaction)?;
            let mut needs_create = false;
            for &name in SECONDARY_INDEX_NAMES {
                match existing.get(name) {
                    None => {
                        needs_create = true;
                    }
                    Some(sql) if secondary_index_needs_upgrade(name, sql) => {
                        if non_empty && !announced {
                            eprintln!(
                                "trace-index: upgrading query indexes on {} (one-time in-place maintenance)...",
                                self.path.display()
                            );
                            announced = true;
                        }
                        transaction
                            .execute_batch(&format!("DROP INDEX IF EXISTS \"{name}\";"))
                            .with_context(|| {
                                format!("failed to drop outdated secondary index {name}")
                            })?;
                        needs_create = true;
                    }
                    Some(_) => {}
                }
            }
            if needs_create {
                if non_empty && !announced {
                    eprintln!(
                        "trace-index: upgrading query indexes on {} (one-time in-place maintenance)...",
                        self.path.display()
                    );
                    announced = true;
                }
                transaction
                    .execute_batch(CREATE_SECONDARY_INDEXES)
                    .context("failed to repair or upgrade secondary indexes")?;
                changed = true;
            }
            transaction
                .commit()
                .context("failed to commit secondary index maintenance")?;
        }

        if changed && non_empty {
            self.analyze_domain_query_planner()?;
            if announced {
                eprintln!(
                    "trace-index: query indexes ready ({:.1}s)",
                    started.elapsed().as_secs_f64()
                );
            }
        }
        Ok(())
    }

    fn initialize_schema(&mut self) -> Result<()> {
        let version: u32 = self
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("failed to read storage format")?;

        if version != 0 && version != 5 && version != STORAGE_FORMAT {
            bail!(
                "storage format {version} does not match current format {STORAGE_FORMAT}; \
                 create a new index database and reindex the source JSONL files"
            );
        }

        if version == 5 {
            self.validate_schema()?;
            self.migrate_format_5_to_6()?;
        }

        if version == 5 || version == STORAGE_FORMAT {
            let validated_version = self.validate_schema()?;
            self.ensure_adapter_revision_column()?;
            self.ensure_projection_revision_column()?;
            super::runtime_constraints::ensure_current_runtimes(&mut self.connection)?;
            // A cold build defers query-only indexes, and in-place upgrades may
            // add or widen covering query indexes. Already-current databases
            // take a lock-free read-only fast path.
            self.ensure_secondary_indexes()?;
            self.connect_public_virtual_tables(validated_version)?;
            return Ok(());
        }

        let transaction = self
            .connection
            .transaction()
            .context("failed to start schema transaction")?;

        transaction
            .execute_batch(CREATE_SCHEMA)
            .context("failed to initialize database schema")?;

        recreate_public_views(&transaction)?;

        transaction
            .execute_batch(CREATE_SECONDARY_INDEXES)
            .context("failed to initialize secondary indexes")?;

        transaction
            .pragma_update(None, "user_version", STORAGE_FORMAT)
            .context("failed to persist storage format")?;
        transaction
            .commit()
            .context("failed to commit schema transaction")?;
        Ok(())
    }

    /// Atomically migrates a Storage Format 5 database to Format 6 in place
    /// inside one `IMMEDIATE` transaction without re-scanning source files.
    ///
    /// Creates `tool_call_search` and its `AFTER DELETE ON domain_items`
    /// trigger, backfills bounded pre-tokenized tool-call inputs directly from
    /// persisted `domain_items.semantic` rows, and sets `PRAGMA user_version = 6`.
    fn migrate_format_5_to_6(&mut self) -> Result<()> {
        let started = Instant::now();
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .context("failed to start Format 5 -> 6 migration transaction")?;

        // Re-check under the write lock in case a concurrent writer already
        // finished migrating while we waited.
        let current_version: u32 = transaction
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("failed to inspect storage format during migration")?;
        if current_version == STORAGE_FORMAT {
            return Ok(());
        }
        if current_version != 5 {
            bail!(
                "storage format {current_version} changed unexpectedly during Format 5 -> 6 migration"
            );
        }

        let non_empty: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM domain_items) OR EXISTS(SELECT 1 FROM trace_sources)",
                [],
                |row| row.get(0),
            )
            .context("failed to inspect whether the database is empty")?;
        if non_empty {
            eprintln!(
                "trace-index: migrating storage format 5 -> 6 (building tool_call_search)..."
            );
        }

        transaction
            .execute_batch(CREATE_TOOL_CALL_SEARCH)
            .context("failed to create tool_call_search table and delete trigger")?;

        let mut indexed_tool_calls = 0_u64;
        {
            let mut select = transaction
                .prepare("SELECT id, semantic FROM domain_items ORDER BY id")
                .context("failed to prepare tool_call_search backfill query")?;
            let mut insert = transaction
                .prepare("INSERT INTO tool_call_search(rowid, input_text) VALUES (?1, ?2)")
                .context("failed to prepare tool_call_search backfill insert")?;
            let mut rows = select
                .query([])
                .context("failed to query domain_items for tool_call_search backfill")?;
            while let Some(row) = rows
                .next()
                .context("failed to read domain_items row during backfill")?
            {
                let item_id: i64 = row.get(0)?;
                let semantic_bytes = match row.get_ref(1)? {
                    rusqlite::types::ValueRef::Text(bytes) => bytes,
                    other => bail!(
                        "stored Item semantic must be UTF-8 text, found {:?}",
                        other.data_type()
                    ),
                };
                let semantic_json = std::str::from_utf8(semantic_bytes)
                    .context("stored Item semantic is not valid UTF-8")?;
                if let Some(input_text) = extract_tool_call_search_text(semantic_json) {
                    insert
                        .execute(rusqlite::params![item_id, input_text])
                        .context("failed to insert backfilled tool_call_search entry")?;
                    indexed_tool_calls += 1;
                }
            }
        }

        transaction
            .pragma_update(None, "user_version", STORAGE_FORMAT)
            .context("failed to update user_version to Storage Format 6")?;
        transaction
            .commit()
            .context("failed to commit Format 5 -> 6 migration")?;

        if non_empty {
            eprintln!(
                "trace-index: migrated storage format 5 -> 6 ({indexed_tool_calls} tool calls indexed in {:.1}s)",
                started.elapsed().as_secs_f64()
            );
        }
        Ok(())
    }

    /// Add private detection bookkeeping before a Runtime vocabulary upgrade
    /// copies `trace_sources` into its current canonical table declaration.
    fn ensure_adapter_revision_column(&mut self) -> Result<()> {
        let has_column = |connection: &Connection| -> Result<bool> {
            Ok(connection
                .prepare("SELECT 1 FROM pragma_table_info('trace_sources') WHERE name='adapter_revision'")?
                .exists([])?)
        };
        if has_column(&self.connection)? {
            return Ok(());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Concurrent writers may have added the column while this one waited.
        if !has_column(&transaction)? {
            transaction.execute_batch(
                "ALTER TABLE trace_sources ADD COLUMN adapter_revision INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        transaction
            .commit()
            .context("failed to upgrade Adapter detection checkpoints")
    }

    /// Add per-Adapter projection revision bookkeeping so upgrading one
    /// Runtime's projection semantics re-projects only that Runtime's Sources.
    fn ensure_projection_revision_column(&mut self) -> Result<()> {
        let has_column = |connection: &Connection| -> Result<bool> {
            Ok(connection
                .prepare(
                    "SELECT 1 FROM pragma_table_info('trace_sources') WHERE name='projection_revision'",
                )?
                .exists([])?)
        };
        if has_column(&self.connection)? {
            return Ok(());
        }
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !has_column(&transaction)? {
            transaction.execute_batch(
                "ALTER TABLE trace_sources ADD COLUMN projection_revision INTEGER NOT NULL DEFAULT 1",
            )?;
        }
        transaction
            .commit()
            .context("failed to upgrade Adapter projection checkpoints")
    }

    pub(crate) fn storage_format(&self) -> Result<u32> {
        self.connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("failed to read storage format")
    }

    fn validate_schema(&self) -> Result<u32> {
        let version = self.storage_format()?;
        // Format 6 adds `tool_call_search` on top of Format 5.
        // Formats 2, 3, 4, and 5 remain read-only queryable in place.
        if !matches!(version, 2 | 3 | 4 | 5 | STORAGE_FORMAT) {
            bail!(
                "storage format {version} does not match current format {STORAGE_FORMAT}; \
                create a new index database and reindex the source JSONL files"
            );
        }

        validate_public_relations(&self.connection, version)?;
        Ok(version)
    }

    fn connect_public_virtual_tables(&self, storage_format: u32) -> Result<()> {
        let sql = if storage_format >= 6 {
            "SELECT rowid FROM item_search WHERE 0;
             SELECT rowid FROM tool_call_search WHERE 0;"
        } else if storage_format == 4 {
            "SELECT rowid FROM item_search WHERE 0;
             SELECT rowid FROM item_search_terms WHERE 0;"
        } else {
            "SELECT rowid FROM item_search WHERE 0;"
        };
        self.connection
            .execute_batch(sql)
            .context("failed to connect public virtual tables")
    }
}

fn existing_secondary_indexes(connection: &Connection) -> Result<HashMap<String, String>> {
    let mut statement = connection
        .prepare("SELECT name, sql FROM sqlite_schema WHERE type = 'index' AND sql IS NOT NULL")
        .context("failed to inspect secondary indexes")?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .context("failed to query secondary indexes")?;
    let mut indexes = HashMap::new();
    for row in rows {
        let (name, sql) = row.context("failed to read secondary index declaration")?;
        indexes.insert(name, sql);
    }
    Ok(indexes)
}

fn secondary_indexes_need_maintenance(connection: &Connection) -> Result<bool> {
    let existing = existing_secondary_indexes(connection)?;
    Ok(SECONDARY_INDEX_NAMES.iter().any(|&name| {
        existing
            .get(name)
            .is_none_or(|sql| secondary_index_needs_upgrade(name, sql))
    }))
}

pub(super) fn register_query_functions(connection: &Connection, storage_format: u32) -> Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8
        | FunctionFlags::SQLITE_DETERMINISTIC
        | FunctionFlags::SQLITE_INNOCUOUS;
    connection
        .create_scalar_function("trigram_query", 1, flags, move |context| {
            if storage_format >= 5 {
                return Err(rusqlite::Error::UserFunctionError(
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "trigram_query() was removed in Storage Format 5; use item_search(search_query('...')) for word, identifier, prefix ('foo*'), or 2+ char CJK searches, or narrow structurally and scan blobs with instr()",
                    )
                    .into(),
                ));
            }
            let literal = context.get::<String>(0)?;
            make_trigram_query(&literal, storage_format).map_err(|message| {
                rusqlite::Error::UserFunctionError(
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into(),
                )
            })
        })
        .context("failed to register trigram_query SQL function")?;
    connection
        .create_scalar_function("search_query", 1, flags, move |context| {
            if storage_format < 4 {
                return Err(rusqlite::Error::UserFunctionError(
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "search_query() requires Storage Format 4 or newer (this database is Format {storage_format}); use item_search(trigram_query('...')) or rebuild as Format {STORAGE_FORMAT}"
                        ),
                    )
                    .into(),
                ));
            }
            let query = context.get::<String>(0)?;
            make_term_search_query(&query).map_err(|message| {
                rusqlite::Error::UserFunctionError(
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into(),
                )
            })
        })
        .context("failed to register search_query SQL function")?;
    connection
        .create_scalar_function("blob_text", 1, flags, |context| {
            use rusqlite::types::{Value, ValueRef};

            match context.get_raw(0) {
                ValueRef::Null => Ok(Value::Null),
                ValueRef::Text(bytes) => {
                    let text = std::str::from_utf8(bytes).map_err(|error| {
                        rusqlite::Error::UserFunctionError(
                            std::io::Error::new(std::io::ErrorKind::InvalidData, error).into(),
                        )
                    })?;
                    Ok(Value::Text(text.to_owned()))
                }
                ValueRef::Blob(bytes) => {
                    decode_blob_text(bytes).map(Value::Text).map_err(|error| {
                        rusqlite::Error::UserFunctionError(
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                format!("{error:#}"),
                            )
                            .into(),
                        )
                    })
                }
                other => Err(rusqlite::Error::UserFunctionError(
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!(
                            "unexpected content_blobs.text type: {:?}",
                            other.data_type()
                        ),
                    )
                    .into(),
                )),
            }
        })
        .context("failed to register blob_text SQL function")?;
    register_search_snippet_functions(connection, flags)?;
    register_regex_functions(connection, flags)
}

fn register_search_snippet_functions(connection: &Connection, flags: FunctionFlags) -> Result<()> {
    for arity in [3_i32, 4_i32] {
        connection
            .create_scalar_function("search_snippet", arity, flags, move |context| {
                let text: Option<String> = context.get(0)?;
                let Some(text) = text else {
                    return Ok(rusqlite::types::Value::Null);
                };
                let query: Option<String> = context.get(1)?;
                let max_chars_raw: i64 = context.get(2)?;
                let max_chars = usize::try_from(max_chars_raw).ok().filter(|&n| n >= 1).ok_or_else(|| {
                    rusqlite::Error::UserFunctionError(
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("search_snippet max_chars must be an integer >= 1, got {max_chars_raw}"),
                        )
                        .into(),
                    )
                })?;
                let literal: Option<String> = if arity == 4 { context.get(3)? } else { None };
                Ok(rusqlite::types::Value::Text(extract_search_snippet(
                    &text,
                    query.as_deref(),
                    max_chars,
                    literal.as_deref(),
                )))
            })
            .context("failed to register search_snippet SQL function")?;
    }
    Ok(())
}

fn make_trigram_query(
    literal: &str,
    storage_format: u32,
) -> std::result::Result<String, &'static str> {
    let characters = literal.chars().collect::<Vec<_>>();
    if characters.len() < 3 {
        if storage_format == 4 {
            return Err("trigram_query requires at least 3 Unicode characters; \
                 use item_search_terms(search_query('...')) for 2+ character words or CJK terms, \
                 or narrow by source, session, role, or time and use instr()");
        }
        return Err("trigram_query requires at least 3 Unicode characters; \
             narrow by source, session, role, or time and use instr(), \
             or rebuild the index as Storage Format 5 to use item_search(search_query('...'))");
    }

    Ok(characters
        .windows(3)
        .map(|window| {
            let token = window.iter().collect::<String>().replace('"', "\"\"");
            format!("\"{token}\"")
        })
        .collect::<Vec<_>>()
        .join(" AND "))
}

pub(crate) fn source_state(connection: &Connection, path: &str) -> Result<Option<SourceState>> {
    connection
        .prepare_cached(
            "SELECT id, adapter, file_size, modified_ns, indexed_bytes, indexed_lines,
                    indexed_fingerprint, status = 'complete', adapter_revision,
                    projection_revision
               FROM trace_sources
              WHERE path = ?1",
        )
        .context("failed to prepare source state query")?
        .query_row([path], |row| {
            Ok(SourceState {
                id: row.get(0)?,
                adapter: row.get(1)?,
                adapter_revision: row.get(8)?,
                projection_revision: row.get(9)?,
                file_size: from_sql_u64(row.get(2)?)?,
                modified_ns: row.get(3)?,
                indexed_bytes: from_sql_u64(row.get(4)?)?,
                indexed_lines: from_sql_u64(row.get(5)?)?,
                indexed_fingerprint: row.get(6)?,
                complete: row.get(7)?,
            })
        })
        .optional()
        .context("failed to read source state")
}

pub(crate) fn to_sql_i64(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value).with_context(|| format!("{field} exceeds SQLite INTEGER range"))
}

fn from_sql_u64(value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

#[cfg(unix)]
pub(crate) fn set_owner_only_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to set owner-only permissions on {}", path.display()))
}

#[cfg(not(unix))]
pub(crate) fn set_owner_only_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[must_use]
pub fn display_database_path(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| PathBuf::from(path))
        .to_string_lossy()
        .into_owned()
}

/// Explains a read-only open failure, naming the one WAL state that causes it.
///
/// A read-only connection cannot recover a write-ahead log by itself, and it
/// locates pages through the `-shm` index it is not allowed to create. Both
/// exist while a writer is attached, so an active `index sync` reads fine; the
/// failing case is a non-empty WAL left behind by a writer that died.
fn explain_read_only_open_failure(path: &Path, error: Option<&rusqlite::Error>) -> String {
    let mut message = format!(
        "failed to open SQLite database read-only {}",
        path.display()
    );
    append_wal_read_only_hints(path, error, &mut message);
    message
}

fn explain_read_only_configure_failure(path: &Path, error: &rusqlite::Error) -> String {
    let mut message = "failed to configure read-only SQLite connection".to_owned();
    append_wal_read_only_hints(path, Some(error), &mut message);
    message
}

/// Appends actionable `SQLite` WAL diagnostics when a read-only open/configure
/// fails due to missing `-shm` recovery or a read-only directory/sandbox.
pub(crate) fn append_wal_read_only_hints(
    path: &Path,
    error: Option<&rusqlite::Error>,
    message: &mut String,
) {
    let mut wal_path = path.as_os_str().to_owned();
    wal_path.push("-wal");
    let wal_bytes = fs::metadata(PathBuf::from(wal_path))
        .map(|metadata| metadata.len())
        .unwrap_or_default();
    let mut shm_path = path.as_os_str().to_owned();
    shm_path.push("-shm");
    let shm_exists = PathBuf::from(shm_path).exists();
    if wal_bytes != 0 && !shm_exists {
        let _ = write!(
            message,
            "\nHint: the write-ahead log holds {wal_bytes} bytes but its -shm index is gone, \
             so a writer exited without checkpointing. Open the database once for writing, \
             for example with `trace-index index sync`, to recover it"
        );
    }
    if error.is_some_and(is_wal_shm_access_error) {
        let dir = path.parent().unwrap_or(path);
        let _ = write!(
            message,
            "\nHint: SQLite WAL mode requires creating/opening the sibling -shm shared-memory \
             file in {} even for read-only queries. If running inside a read-only sandbox or \
             read-only directory, allow write access to {} or run outside the sandbox so SQLite \
             can coordinate WAL snapshots safely",
            dir.display(),
            dir.display()
        );
    }
}

fn is_wal_shm_access_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::CannotOpen | rusqlite::ErrorCode::ReadOnly,
                ..
            },
            _
        )
    )
}

pub(crate) fn read_only_database_uri(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .with_context(|| format!("database path is not valid UTF-8: {}", path.display()))?;
    let mut uri = String::with_capacity(path.len() + 32);
    uri.push_str("file:");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
            uri.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
        }
    }
    uri.push_str("?mode=ro");
    Ok(uri)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use rusqlite::Connection;
    use tempfile::tempdir;

    use super::{Store, make_trigram_query};

    #[test]
    fn builds_escaped_overlapping_trigram_queries() {
        assert_eq!(
            make_trigram_query("智能体使用", 4).expect("trigram query"),
            "\"智能体\" AND \"能体使\" AND \"体使用\""
        );
        assert_eq!(
            make_trigram_query("a\"bc", 4).expect("escaped trigram query"),
            "\"a\"\"b\" AND \"\"\"bc\""
        );
        let err_v4 = make_trigram_query("中文", 4).expect_err("short literal on Format 4");
        assert!(err_v4.contains("item_search_terms"));
        let err_v3 = make_trigram_query("中文", 3).expect_err("short literal on Format 3");
        assert!(!err_v3.contains("item_search_terms"));
        assert!(err_v3.contains("Storage Format 5"));
    }

    #[test]
    fn opens_an_existing_index_read_only() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        drop(Store::open(&database).expect("create index"));

        let store = Store::open_read_only(&database).expect("open index read-only");
        let version: u32 = store
            .connection()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read storage format");
        assert_eq!(version, super::STORAGE_FORMAT);
    }

    #[test]
    fn reopens_an_existing_index_for_incremental_writes() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        drop(Store::open(&database).expect("create index"));

        let reopened = Store::open(&database).expect("reopen index for writes");
        reopened
            .connection()
            .execute(
                "INSERT INTO trace_sources(adapter, path) VALUES ('codex', '/tmp/trace.jsonl')",
                [],
            )
            .expect("write through reopened index");
    }

    #[test]
    fn write_open_repairs_query_indexes_missing_after_an_interrupted_cold_build() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        drop(Store::open(&database).expect("create index"));

        let connection = Connection::open(&database).expect("open database directly");
        connection
            .execute_batch("DROP INDEX items_role;")
            .expect("simulate interrupted index build");
        drop(connection);

        let repaired = Store::open(&database).expect("repair indexes on write open");
        let count: i64 = repaired
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = 'items_role'",
                [],
                |row| row.get(0),
            )
            .expect("inspect repaired index");
        assert_eq!(count, 1, "query index was not repaired");
    }

    #[test]
    fn read_only_open_uses_sqlite_snapshot_locking_during_a_concurrent_write() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        drop(Store::open(&database).expect("create index"));
        let reader = Store::open_read_only(&database).expect("open index read-only");

        reader
            .connection()
            .execute_batch("BEGIN")
            .expect("begin read transaction");
        let initial_sources: i64 = reader
            .connection()
            .query_row("SELECT COUNT(*) FROM trace_sources", [], |row| row.get(0))
            .expect("establish read snapshot");
        assert_eq!(initial_sources, 0);

        let writer = Connection::open(&database).expect("open concurrent writer");
        writer
            .execute(
                "INSERT INTO trace_sources(adapter, path) VALUES ('codex', '/tmp/trace.jsonl')",
                [],
            )
            .expect("commit concurrent write");

        let snapshot_sources: i64 = reader
            .connection()
            .query_row("SELECT COUNT(*) FROM trace_sources", [], |row| row.get(0))
            .expect("read original snapshot");
        assert_eq!(snapshot_sources, 0);
        reader
            .connection()
            .execute_batch("COMMIT")
            .expect("finish read transaction");

        let refreshed_sources: i64 = reader
            .connection()
            .query_row("SELECT COUNT(*) FROM trace_sources", [], |row| row.get(0))
            .expect("read refreshed snapshot");
        assert_eq!(refreshed_sources, 1);
    }

    #[test]
    fn opens_read_only_while_a_writer_holds_an_uncheckpointed_wal() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        // The writer stays open for the whole test, which is what an `index
        // sync` looks like from a reader's side.
        let writer = Store::open(&database).expect("create index");
        writer
            .connection()
            .execute_batch("PRAGMA wal_autocheckpoint = 0")
            .expect("hold the write-ahead log");
        for ordinal in 0..64 {
            writer
                .connection()
                .execute(
                    "INSERT INTO trace_sources(adapter, path) VALUES ('codex', ?1)",
                    [format!("/tmp/trace-{ordinal}.jsonl")],
                )
                .expect("write while holding the log");
        }

        let mut wal_path = database.clone().into_os_string();
        wal_path.push("-wal");
        let wal_bytes = fs::metadata(PathBuf::from(wal_path))
            .expect("write-ahead log exists")
            .len();
        assert!(wal_bytes > 0, "test needs an uncheckpointed log");

        // An earlier revision refused here purely because the log was
        // non-empty, making a long index run unobservable through this tool.
        let reader = Store::open_read_only(&database).expect("read during an active write");
        let sources: i64 = reader
            .connection()
            .query_row("SELECT COUNT(*) FROM trace_sources", [], |row| row.get(0))
            .expect("count sources mid-write");
        assert_eq!(sources, 64);
    }

    #[test]
    fn has_no_indexes_redundant_with_unique_constraints() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("create index");
        let duplicates: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*)
                   FROM sqlite_schema
                  WHERE type = 'index'
                    AND name IN (
                        'trace_records_source',
                        'session_sources_source',
                        'loops_session',
                        'loops_source'
                    )",
                [],
                |row| row.get(0),
            )
            .expect("inspect indexes");
        assert_eq!(duplicates, 0);
    }

    #[test]
    fn stores_item_text_only_in_primary_contents() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("create index");
        let duplicate_columns: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*)
                   FROM pragma_table_info('trace_events')
                  WHERE name IN ('searchable_text', 'text_truncated')",
                [],
                |row| row.get(0),
            )
            .expect("inspect event columns");
        assert_eq!(duplicate_columns, 0);
    }

    #[test]
    fn read_only_open_supports_uri_reserved_path_characters() {
        let directory = tempdir().expect("temp directory");
        let nested = directory.path().join("index space # percent %");
        fs::create_dir(&nested).expect("create nested directory");
        let database = nested.join("index.sqlite");
        drop(Store::open(&database).expect("create index"));

        Store::open_read_only(&database).expect("open escaped path read-only");
    }

    #[test]
    fn read_only_open_does_not_create_a_missing_database() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("missing.sqlite");

        assert!(Store::open_read_only(&database).is_err());
        assert!(!database.exists());
    }

    #[test]
    fn rejects_a_different_storage_format_without_mutating_it() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("other.sqlite");
        let connection = Connection::open(&database).expect("open database");
        // Relative to the current format rather than a literal, which this test
        // used to be: it hard-coded a number that happened to differ, and said
        // nothing when the format later became that number.
        let other_format = super::STORAGE_FORMAT + 1;
        connection
            .execute_batch(&format!(
                "CREATE TABLE sentinel(value TEXT);
                 PRAGMA user_version = {other_format};"
            ))
            .expect("create different format");
        drop(connection);

        let error = Store::open(&database)
            .err()
            .expect("reject different storage format");
        assert!(error.to_string().contains("reindex the source JSONL files"));

        let connection = Connection::open(&database).expect("reopen database");
        let version: u32 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("read unchanged format");
        assert_eq!(version, other_format);
        let new_tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema
                  WHERE type = 'table' AND name LIKE 'trace_%'",
                [],
                |row| row.get(0),
            )
            .expect("inspect unchanged database");
        assert_eq!(new_tables, 0);
    }

    #[test]
    fn decompresses_zstd_blobs_and_passes_plain_text_through_blobs_view() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let mut store = Store::open(&database).expect("create index");

        let short_text = "short text under compression threshold";
        let long_text = "compressed semantic blob payload ".repeat(40);
        let mut blobs = crate::storage::blob::BlobCache::for_connection(store.connection())
            .expect("init blob cache");
        let mut telemetry = crate::indexing::telemetry::IndexTelemetry::default();
        let transaction = store.connection_mut().transaction().expect("begin tx");
        let short_id = blobs
            .intern(
                &transaction,
                &crate::adapters::projection::BoundedText::bounded(short_text, 64 * 1024),
                &mut telemetry,
            )
            .expect("intern short blob");
        let long_id = blobs
            .intern(
                &transaction,
                &crate::adapters::projection::BoundedText::bounded(&long_text, 64 * 1024),
                &mut telemetry,
            )
            .expect("intern long blob");
        transaction.commit().expect("commit blobs");

        let short_storage_type: String = store
            .connection()
            .query_row(
                "SELECT typeof(text) FROM content_blobs WHERE id = ?1",
                [short_id],
                |row| row.get(0),
            )
            .expect("inspect short blob type");
        let long_storage_type: String = store
            .connection()
            .query_row(
                "SELECT typeof(text) FROM content_blobs WHERE id = ?1",
                [long_id],
                |row| row.get(0),
            )
            .expect("inspect long blob type");
        assert_eq!(short_storage_type, "text");
        assert_eq!(long_storage_type, "blob");

        let decoded_short: String = store
            .connection()
            .query_row(
                "SELECT text FROM blobs WHERE blob_id = ?1",
                [short_id],
                |row| row.get(0),
            )
            .expect("read short blob via public view");
        let decoded_long: String = store
            .connection()
            .query_row(
                "SELECT text FROM blobs WHERE blob_id = ?1",
                [long_id],
                |row| row.get(0),
            )
            .expect("read compressed blob via public view");
        assert_eq!(decoded_short, short_text);
        assert_eq!(decoded_long, long_text);
    }

    #[test]
    fn opens_format_3_4_and_5_databases_read_only() {
        let directory = tempdir().expect("temp directory");
        let format3_db = directory.path().join("format3.sqlite");
        let store = Store::open(&format3_db).expect("create index");
        store
            .connection()
            .execute_batch(
                "DROP TRIGGER delete_tool_call_search_after_item_delete;
                 DROP TABLE tool_call_search;
                 DROP TABLE item_search;
                 CREATE VIRTUAL TABLE item_search USING fts5(
                     text, content = '', tokenize = 'trigram', detail = 'none', contentless_delete = 1
                 );
                 DROP VIEW blobs;
                 CREATE VIEW blobs AS
                 SELECT b.id AS \"blob_id\",
                        b.text AS \"text\",
                        b.full_bytes AS \"full_bytes\",
                        b.estimated_tokens AS \"estimated_tokens\"
                 FROM content_blobs b;
                 INSERT INTO content_blobs(id, hash, text, full_bytes, estimated_tokens)
                 VALUES (1, X'01', 'legacy format 3 text', 20, 5);
                 PRAGMA user_version = 3;",
            )
            .expect("downgrade fixture to format 3 shape");
        drop(store);

        let reader3 = Store::open_read_only(&format3_db).expect("open format 3 database read-only");
        assert_eq!(reader3.storage_format().expect("format"), 3);
        let text: String = reader3
            .connection()
            .query_row("SELECT text FROM blobs WHERE blob_id = 1", [], |row| {
                row.get(0)
            })
            .expect("read format 3 blob");
        assert_eq!(text, "legacy format 3 text");

        let format4_db = directory.path().join("format4.sqlite");
        let store4 = Store::open(&format4_db).expect("create index");
        store4
            .connection()
            .execute_batch(
                "DROP TRIGGER delete_tool_call_search_after_item_delete;
                 DROP TABLE tool_call_search;
                 DROP TABLE item_search;
                 CREATE VIRTUAL TABLE item_search USING fts5(
                     text, content = '', tokenize = 'trigram', detail = 'none', contentless_delete = 1
                 );
                 CREATE VIRTUAL TABLE item_search_terms USING fts5(
                     text, content = '', tokenize = 'unicode61 tokenchars ''_''', detail = 'full', contentless_delete = 1
                 );
                 PRAGMA user_version = 4;",
            )
            .expect("downgrade fixture to format 4 shape");
        drop(store4);

        let reader4 = Store::open_read_only(&format4_db).expect("open format 4 database read-only");
        assert_eq!(reader4.storage_format().expect("format"), 4);

        let format5_db = directory.path().join("format5.sqlite");
        let store5 = Store::open(&format5_db).expect("create index");
        store5
            .connection()
            .execute_batch(
                "DROP TRIGGER delete_tool_call_search_after_item_delete;
                 DROP TABLE tool_call_search;
                 PRAGMA user_version = 5;",
            )
            .expect("downgrade fixture to format 5 shape");
        drop(store5);

        let reader5 = Store::open_read_only(&format5_db).expect("open format 5 database read-only");
        assert_eq!(reader5.storage_format().expect("format"), 5);
    }

    fn migration_fixture_items() -> Vec<crate::adapters::projection::ItemProjection> {
        use crate::adapters::projection::{ItemDetail, ItemProjection, ToolOutputFacts};
        use crate::adapters::semantic;

        let item = |seq: u64, role: &str, detail: ItemDetail| ItemProjection {
            seq,
            record_seq: seq,
            secondary_seqs: Vec::new(),
            ts_ms: Some(1_000 + i64::try_from(seq).expect("seq")),
            semantic_role: role.to_owned(),
            basis: semantic::basis::RECORD_KIND.to_owned(),
            preview: None,
            detail,
            linked_session_native_id: None,
            searchable: false,
        };
        vec![
            item(
                0,
                semantic::HUMAN_REQUEST,
                ItemDetail::Message { has_images: false },
            ),
            item(
                1,
                semantic::AGENT_TOOL_CALL,
                ItemDetail::ToolCall {
                    call_id: "c1".to_owned(),
                    name: Some("hiddenToolName".to_owned()),
                    cmd: None,
                    cmd_lang: None,
                    workdir: None,
                    args: Some(
                        r#"{"file_path":"docs/SKILL.md","note":"智能体使用指南"}"#.to_owned(),
                    ),
                    syntax: None,
                },
            ),
            item(
                2,
                semantic::AGENT_TOOL_CALL,
                ItemDetail::ToolCall {
                    call_id: "c2".to_owned(),
                    name: Some("exec_command".to_owned()),
                    cmd: Some("rg SKILL.md src/".to_owned()),
                    cmd_lang: Some(crate::shell::syntax::lang::SHELL),
                    workdir: None,
                    args: Some(r#"{"cmd":"rg SKILL.md"}"#.to_owned()),
                    syntax: None,
                },
            ),
            item(
                3,
                semantic::TOOL_OUTPUT,
                ItemDetail::ToolOutput {
                    call_id: "c1".to_owned(),
                    output: None,
                    facts: ToolOutputFacts {
                        exit_code: Some(0),
                        nonzero_exit: Some(false),
                        ..Default::default()
                    },
                },
            ),
        ]
    }

    fn seed_fresh_format_6_migration_fixture(fresh: &mut Store) {
        let mut blobs = crate::storage::blob::BlobCache::default();
        let mut telemetry = crate::indexing::telemetry::IndexTelemetry::new();
        let tx = fresh.connection_mut().transaction().expect("fresh tx");
        tx.execute(
            "INSERT INTO trace_sources(id, adapter, path, status)
             VALUES (1, 'codex', '/nonexistent/deleted-source.jsonl', 'complete')",
            [],
        )
        .expect("insert source");
        let mut record_ids = std::collections::HashMap::new();
        for seq in 0_u64..4 {
            tx.execute(
                "INSERT INTO trace_records(source_id, seq, byte_offset, byte_length, raw_hash, parse_status)
                 VALUES (1, ?1, ?1, 10, 'h', 'ok')",
                [i64::try_from(seq).expect("seq")],
            )
            .expect("insert record");
            record_ids.insert(seq, tx.last_insert_rowid());
        }
        let mut shell_parser = crate::shell::syntax::ShellParser::new();
        let mut session = crate::adapters::projection::SessionProjection {
            runtime: None,
            session_uuid: "sess-deleted-src".to_owned(),
            identity_confirmed: true,
            start_seq: 0,
            started_at: None,
            cwd: None,
            title: None,
            forked_from_native_id: None,
            forked_from_locator: None,
            forked_from_record_seq: None,
            delegated_from_native_id: None,
            delegated_from_record_seq: None,
            items: migration_fixture_items(),
            loops: Vec::new(),
        };
        shell_parser.parse_declared_commands(&mut session, 64 * 1024);
        crate::storage::persist::write_session(
            &tx,
            1,
            &session,
            &record_ids,
            &mut blobs,
            &mut telemetry,
        )
        .expect("write fresh session");
        tx.commit().expect("commit fresh");
    }

    #[test]
    fn write_open_migrates_format_5_to_6_in_place_matching_fresh_build() {
        let dir = tempdir().expect("tempdir");
        let migrated_db = dir.path().join("migrated.sqlite");
        let fresh_db = dir.path().join("fresh.sqlite");

        {
            let store = Store::open(&migrated_db).expect("create db");
            store
                .connection()
                .execute_batch(
                    r#"
                    DROP TRIGGER delete_tool_call_search_after_item_delete;
                    DROP TABLE tool_call_search;
                    INSERT INTO trace_sources(id, adapter, path, status)
                    VALUES (1, 'codex', '/nonexistent/deleted-source.jsonl', 'complete');
                    INSERT INTO trace_records(id, source_id, seq, byte_offset, byte_length, raw_hash, parse_status)
                    VALUES (1, 1, 0, 0, 10, 'h1', 'ok');
                    INSERT INTO domain_sessions(id, runtime, native_id)
                    VALUES (1, 'codex', 'sess-deleted-src');
                    INSERT INTO session_sources(session_id, source_id, identity_record_id)
                    VALUES (1, 1, 1);
                    INSERT INTO domain_items(id, session_id, source_id, occurred_at, semantic) VALUES
                        (1, 1, 1, 1000, '{"role":"human.request","value":{"has_images":false},"evidence_strength":"structural"}'),
                        (2, 1, 1, 1001, '{"role":"agent.tool_call","value":{"tool_name":"hiddenToolName","arguments":{"file_path":"docs/SKILL.md","note":"智能体使用指南"}},"evidence_strength":"structural"}'),
                        (3, 1, 1, 1002, '{"role":"agent.tool_call.shell","value":{"tool_name":"exec_command","arguments":{"cmd":"rg SKILL.md"},"shell_fragments":[{"text":{"value":"rg SKILL.md src/","full_bytes":16,"estimated_tokens":4},"completeness":"complete","statements":[]}]},"evidence_strength":"structural"}'),
                        (4, 1, 1, 1003, '{"role":"tool.output","value":{"call_item_id":2,"exit_code":0,"failed":false},"evidence_strength":"structural"}');
                    PRAGMA user_version = 5;
                    "#,
                )
                .expect("seed format 5 fixture");
        }

        let ro = Store::open_read_only(&migrated_db).expect("read-only open format 5");
        assert_eq!(ro.storage_format().expect("format"), 5);
        drop(ro);

        let migrated = Store::open(&migrated_db).expect("migrate 5 -> 6");
        assert_eq!(
            migrated.storage_format().expect("migrated format"),
            super::STORAGE_FORMAT
        );
        let preserved_path: String = migrated
            .connection()
            .query_row("SELECT path FROM trace_sources WHERE id = 1", [], |r| {
                r.get(0)
            })
            .expect("source preserved");
        assert_eq!(preserved_path, "/nonexistent/deleted-source.jsonl");

        let mut fresh = Store::open(&fresh_db).expect("create fresh format 6");
        seed_fresh_format_6_migration_fixture(&mut fresh);

        for query in ["SKILL.md", "智能体使用", "hiddenToolName", "exec_command"] {
            let query_hits = |conn: &Connection| -> Vec<i64> {
                conn.prepare("SELECT rowid FROM tool_call_search(search_query(?1)) ORDER BY rowid")
                    .expect("prepare search")
                    .query_map([query], |row| row.get(0))
                    .expect("run search")
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .expect("collect hits")
            };
            let migrated_hits = query_hits(migrated.connection());
            assert_eq!(
                migrated_hits,
                query_hits(fresh.connection()),
                "migrated vs fresh mismatch for query {query:?}"
            );
            match query {
                "SKILL.md" => assert_eq!(migrated_hits, vec![2, 3]),
                "智能体使用" => assert_eq!(migrated_hits, vec![2]),
                "hiddenToolName" | "exec_command" => assert!(migrated_hits.is_empty()),
                _ => unreachable!(),
            }
        }

        migrated
            .connection()
            .execute("DELETE FROM domain_items WHERE id = 2", [])
            .expect("delete migrated item");
        let after_del: Vec<i64> = migrated
            .connection()
            .prepare("SELECT rowid FROM tool_call_search(search_query('SKILL.md')) ORDER BY rowid")
            .expect("prepare post-delete")
            .query_map([], |row| row.get(0))
            .expect("query post-delete")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect post-delete");
        assert_eq!(after_del, vec![3]);
        migrated
            .connection()
            .execute(
                "INSERT INTO tool_call_search(tool_call_search) VALUES('integrity-check')",
                [],
            )
            .expect("integrity-check on migrated DB");
    }

    #[test]
    fn optimize_query_planner_populates_stat1_and_keeps_read_only_open_valid() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("stats.sqlite");
        let mut store = Store::open(&database).expect("create index");
        assert!(!store.has_query_planner_stats().expect("check stats"));

        store
            .connection()
            .execute_batch(
                "INSERT INTO trace_sources(id, path, adapter, file_size, modified_ns, indexed_bytes, indexed_lines, indexed_fingerprint, status)
                 VALUES (1, '/tmp/a.jsonl', 'codex', 100, 1, 100, 2, 'abc', 'indexed');
                 INSERT INTO trace_records(id, source_id, seq, byte_offset, byte_length, raw_hash, ts_ms, parse_status)
                 VALUES (1, 1, 0, 0, 50, 'h1', 1000, 'ok');
                 INSERT INTO domain_sessions(id, runtime, native_id)
                 VALUES (1, 'codex', 'sess-1');",
            )
            .expect("seed source and session");
        {
            let tx = store.connection().unchecked_transaction().expect("seed tx");
            let mut stmt = tx
                .prepare(
                    "INSERT INTO domain_items(id, session_id, source_id, occurred_at, semantic)
                     VALUES (?1, 1, 1, ?2, ?3)",
                )
                .expect("prepare seed");
            for idx in 1_i64..=50 {
                let call_id = idx * 2 - 1;
                let out_id = idx * 2;
                stmt.execute((
                    call_id,
                    1_000 + call_id,
                    "{\"role\":\"agent.tool_call.shell\",\"value\":{\"tool_name\":\"exec_command\"},\"evidence_strength\":\"structural\"}",
                ))
                .expect("insert call");
                stmt.execute((
                    out_id,
                    1_000 + out_id,
                    format!(
                        "{{\"role\":\"tool.output\",\"value\":{{\"call_item_id\":{call_id},\"exit_code\":1,\"failed\":true}},\"evidence_strength\":\"structural\"}}"
                    ),
                ))
                .expect("insert output");
            }
            drop(stmt);
            tx.commit().expect("commit seed");
        }

        store
            .optimize_query_planner()
            .expect("optimize query planner");
        assert!(store.has_query_planner_stats().expect("stats created"));
        let stat_count: i64 = store
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'domain_items'",
                [],
                |row| row.get(0),
            )
            .expect("count domain_items stat1 rows");
        assert!(stat_count >= 1);
        drop(store);

        let reader = Store::open_read_only(&database).expect("read-only open after ANALYZE");
        let plan: Vec<String> = reader
            .connection()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT c.item_id, o.item_id
                 FROM items c
                 JOIN items o
                   ON json_extract(o.semantic, '$.role') = 'tool.output'
                  AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
                 WHERE json_extract(c.semantic, '$.role') = 'agent.tool_call.shell'
                 ORDER BY c.occurred_at DESC
                 LIMIT 5",
            )
            .expect("prepare explain")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query explain")
            .collect::<std::result::Result<_, _>>()
            .expect("collect explain");
        assert!(
            plan.iter().any(|step| step.contains("items_call_item_id")),
            "expected items_call_item_id index in join plan, got: {plan:?}"
        );
    }

    #[test]
    fn read_only_wal_error_hint_explains_shm_sandbox_requirement() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("index.sqlite");

        for code in [
            rusqlite::ErrorCode::CannotOpen,
            rusqlite::ErrorCode::ReadOnly,
        ] {
            let err = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error {
                    code,
                    extended_code: 14,
                },
                None,
            );
            let mut msg = "failed to configure read-only SQLite connection".to_owned();
            super::append_wal_read_only_hints(&db, Some(&err), &mut msg);
            assert!(msg.contains("SQLite WAL mode requires"), "{msg}");
            assert!(msg.contains("-shm"), "{msg}");
            assert!(msg.contains(&dir.path().display().to_string()), "{msg}");
        }

        let unrelated = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseBusy,
                extended_code: 5,
            },
            None,
        );
        let mut msg = "busy".to_owned();
        super::append_wal_read_only_hints(&db, Some(&unrelated), &mut msg);
        assert_eq!(msg, "busy");
    }

    #[cfg(unix)]
    #[test]
    fn read_only_directory_emits_wal_shm_hint() {
        use std::os::unix::fs::PermissionsExt as _;

        struct RestorePerm<'a>(&'a std::path::Path);
        impl Drop for RestorePerm<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let dir = tempdir().expect("tempdir");
        let ro_dir = dir.path().join("ro");
        fs::create_dir_all(&ro_dir).expect("mkdir ro");
        let database = ro_dir.join("index.sqlite");
        {
            let _store = Store::open(&database).expect("create WAL store");
        }

        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("chmod 555");
        let _guard = RestorePerm(&ro_dir);

        // Skip assertion if running as root (CAP_DAC_OVERRIDE ignores 0555).
        if let Err(err) = Store::open_read_only(&database) {
            let rendered = format!("{err:#}");
            assert!(
                rendered.contains("SQLite WAL mode requires") && rendered.contains("-shm"),
                "expected WAL -shm hint in error: {rendered}"
            );
        }
    }

    fn seed_multi_runtime_upgrade_fixture(store: &mut Store) {
        let tx = store.connection_mut().transaction().expect("seed tx");
        tx.execute_batch(
            "INSERT INTO trace_sources(id, path, adapter, file_size, modified_ns, indexed_bytes, indexed_lines, indexed_fingerprint, status)
             VALUES
                 (1, '/tmp/codex.jsonl', 'codex', 100, 1, 100, 1, 'h1', 'complete'),
                 (2, '/tmp/pi.jsonl', 'pi', 100, 1, 100, 1, 'h2', 'complete');",
        )
        .expect("seed sources");
        for session_id in 1_i64..=20 {
            let runtime = if session_id <= 18 { "codex" } else { "pi" };
            tx.execute(
                "INSERT INTO domain_sessions(id, runtime, native_id) VALUES (?1, ?2, ?3)",
                rusqlite::params![session_id, runtime, format!("sess-{session_id}")],
            )
            .expect("seed session");
        }
        let mut item_id = 1_i64;
        let mut stmt = tx
            .prepare(
                "INSERT INTO domain_items(id, session_id, source_id, occurred_at, semantic)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .expect("prepare item seed");
        for session_id in 1_i64..=18 {
            for idx in 0_i64..35 {
                let call_id = item_id;
                item_id += 1;
                stmt.execute(rusqlite::params![
                    call_id,
                    session_id,
                    1_i64,
                    1_000 + call_id,
                    "{\"role\":\"agent.tool_call.shell\",\"value\":{\"tool_name\":\"exec_command\"},\"evidence_strength\":\"structural\"}",
                ])
                .expect("insert codex call");
                let out_id = item_id;
                item_id += 1;
                let failed = idx % 5 == 0;
                stmt.execute(rusqlite::params![
                    out_id,
                    session_id,
                    1_i64,
                    1_000 + out_id,
                    format!(
                        "{{\"role\":\"tool.output\",\"value\":{{\"call_item_id\":{call_id},\"exit_code\":{},\"failed\":{failed}}},\"evidence_strength\":\"structural\"}}",
                        i32::from(failed),
                    ),
                ])
                .expect("insert codex output");
            }
        }
        for session_id in 19_i64..=20 {
            for idx in 0_i64..5 {
                let call_id = item_id;
                item_id += 1;
                stmt.execute(rusqlite::params![
                    call_id,
                    session_id,
                    2_i64,
                    2_000 + call_id,
                    if idx < 3 {
                        "{\"role\":\"agent.tool_call.shell\",\"value\":{\"tool_name\":\"bash\"},\"evidence_strength\":\"structural\"}"
                    } else {
                        "{\"role\":\"agent.tool_call\",\"value\":{\"tool_name\":\"read\"},\"evidence_strength\":\"structural\"}"
                    },
                ])
                .expect("insert pi call");
                let out_id = item_id;
                item_id += 1;
                let failed = idx == 0;
                stmt.execute(rusqlite::params![
                    out_id,
                    session_id,
                    2_i64,
                    2_000 + out_id,
                    format!(
                        "{{\"role\":\"tool.output\",\"value\":{{\"call_item_id\":{call_id},\"exit_code\":{},\"failed\":{failed}}},\"evidence_strength\":\"structural\"}}",
                        i32::from(failed),
                    ),
                ])
                .expect("insert pi output");
            }
        }
        drop(stmt);
        tx.commit().expect("commit seed");
    }

    fn assert_upgraded_pi_aggregation(reader: &Store) {
        let sql = "SELECT s.runtime,
                          json_extract(c.semantic, '$.role') AS call_role,
                          json_extract(c.semantic, '$.value.tool_name') AS tool_name,
                          COUNT(*) AS calls,
                          COUNT(DISTINCT c.session_id) AS sessions,
                          SUM(CASE WHEN json_extract(o.semantic, '$.value.failed') = 1
                                     OR json_extract(o.semantic, '$.value.exit_code') <> 0
                                   THEN 1 ELSE 0 END) AS failed_calls
                     FROM sessions s
                     JOIN items c ON c.session_id = s.session_id
                     LEFT JOIN items o
                       ON json_extract(o.semantic, '$.role') = 'tool.output'
                      AND json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
                    WHERE s.runtime = 'pi'
                      AND json_extract(c.semantic, '$.role') IN ('agent.tool_call', 'agent.tool_call.shell')
                    GROUP BY s.runtime, call_role, tool_name
                    ORDER BY calls DESC, tool_name ASC";
        let plan: Vec<String> = reader
            .connection()
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .expect("prepare explain")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("query explain")
            .collect::<std::result::Result<_, _>>()
            .expect("collect explain");
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH") && step.contains("items_session_role_tool")),
            "expected items_session_role_tool after in-place upgrade, got: {plan:?}"
        );
        assert!(
            plan.iter()
                .any(|step| step.contains("SEARCH") && step.contains("items_call_item_id")),
            "expected items_call_item_id after in-place upgrade, got: {plan:?}"
        );

        let rows: Vec<(String, String, String, i64, i64, i64)> = reader
            .connection()
            .prepare(sql)
            .expect("prepare agg")
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .expect("query agg")
            .collect::<std::result::Result<_, _>>()
            .expect("collect agg");
        assert_eq!(
            rows,
            vec![
                (
                    "pi".to_owned(),
                    "agent.tool_call.shell".to_owned(),
                    "bash".to_owned(),
                    6,
                    2,
                    2
                ),
                (
                    "pi".to_owned(),
                    "agent.tool_call".to_owned(),
                    "read".to_owned(),
                    4,
                    2,
                    0
                ),
            ]
        );
    }

    #[test]
    fn write_open_upgrades_secondary_indexes_and_refreshes_stats_in_place() {
        let dir = tempdir().expect("tempdir");
        let database = dir.path().join("upgrade.sqlite");
        let mut store = Store::open(&database).expect("create Format 5 index");
        seed_multi_runtime_upgrade_fixture(&mut store);
        drop(store);

        // Simulate a pre-upgrade Format 5 database: missing items_session_role_tool,
        // old 1-column items_call_item_id, and analysis_limit=400 capped stats.
        {
            let raw = Connection::open(&database).expect("open raw db");
            raw.execute_batch(
                "DROP INDEX items_session_role_tool;
                 DROP INDEX items_call_item_id;
                 CREATE INDEX items_call_item_id
                     ON domain_items(json_extract(semantic, '$.value.call_item_id'))
                     WHERE json_extract(semantic, '$.value.call_item_id') IS NOT NULL;
                 PRAGMA analysis_limit = 400;
                 ANALYZE;",
            )
            .expect("downgrade indexes to pre-upgrade Format 5 shape");
            assert!(
                super::secondary_indexes_need_maintenance(&raw).expect("detect needed maintenance")
            );
        }

        let upgraded = Store::open(&database).expect("upgrade Format 5 indexes in place");
        assert!(
            !super::secondary_indexes_need_maintenance(upgraded.connection())
                .expect("verify maintenance complete")
        );

        let session_role_tool_sql: String = upgraded
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = 'items_session_role_tool'",
                [],
                |row| row.get(0),
            )
            .expect("items_session_role_tool created");
        assert!(session_role_tool_sql.contains("'$.value.tool_name'"));

        let call_item_id_sql: String = upgraded
            .connection()
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type = 'index' AND name = 'items_call_item_id'",
                [],
                |row| row.get(0),
            )
            .expect("items_call_item_id upgraded");
        assert!(call_item_id_sql.contains("'$.role'"), "{call_item_id_sql}");
        assert!(
            call_item_id_sql.contains("'$.value.failed'"),
            "{call_item_id_sql}"
        );
        assert!(
            call_item_id_sql.contains("'$.value.exit_code'"),
            "{call_item_id_sql}"
        );

        let items_role_stat: String = upgraded
            .connection()
            .query_row(
                "SELECT stat FROM sqlite_stat1 WHERE tbl = 'domain_items' AND idx = 'items_role'",
                [],
                |row| row.get(0),
            )
            .expect("read items_role stat1");
        let avg_per_role: u64 = items_role_stat
            .split_whitespace()
            .nth(1)
            .and_then(|part| part.parse().ok())
            .expect("parse items_role avg_per_key");
        // Fixture has 1280 items across 3 roles (~427/role), exceeding the 401
        // cap that analysis_limit=400 would otherwise record.
        assert!(
            avg_per_role > u64::from(super::QUERY_PLANNER_ANALYSIS_LIMIT) + 1,
            "expected exact items_role stat1 after upgrade, got: {items_role_stat}"
        );
        let new_idx_stats: i64 = upgraded
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_stat1
                  WHERE tbl = 'domain_items'
                    AND idx IN ('items_session_role_tool', 'items_call_item_id')",
                [],
                |row| row.get(0),
            )
            .expect("count upgraded index stat1 rows");
        assert_eq!(new_idx_stats, 2);
        drop(upgraded);

        let reopened = Store::open(&database).expect("reopen upgraded db");
        assert!(
            !super::secondary_indexes_need_maintenance(reopened.connection())
                .expect("steady-state fast path")
        );
        drop(reopened);

        let reader = Store::open_read_only(&database).expect("open upgraded db read-only");
        assert_upgraded_pi_aggregation(&reader);
    }
}
