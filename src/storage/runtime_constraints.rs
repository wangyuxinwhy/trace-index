//! Additive Runtime vocabulary upgrade for existing Format 5 databases.
//!
//! The public objects and columns do not change. When an existing Format 5
//! database carries an older `CHECK` constraint that omits a currently
//! supported Runtime, rebuild only those constrained tables while preserving
//! every row, identity, index, and trigger in one transaction. Read-only opens
//! never call this upgrade, and already-current databases return on a
//! lock-free read check without toggling pragmas or starting a write
//! transaction.

use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::adapters::adapter::AdapterKind;

use super::schema::CREATE_SCHEMA;

const TABLES: &[&str] = &["trace_sources", "domain_sessions", "item_session_links"];

pub(super) fn ensure_current_runtimes(connection: &mut Connection) -> Result<()> {
    // Fast path: check `sqlite_schema` read-only before touching connection
    // pragmas or acquiring a write lock. Already-current databases incur zero
    // write-lock contention.
    if !needs_upgrade(connection)? {
        return Ok(());
    }

    let foreign_keys: bool = connection.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
    let legacy_alter: bool =
        connection.pragma_query_value(None, "legacy_alter_table", |r| r.get(0))?;
    // SQLite requires disabling FK enforcement outside the transaction when
    // replacing referenced tables. Targeted integrity checks run before commit
    // and settings are restored on both success and failure. No sqlite_schema
    // writes are used.
    connection.pragma_update(None, "foreign_keys", false)?;
    let result = upgrade(connection);
    let restore_legacy = connection.pragma_update(None, "legacy_alter_table", legacy_alter);
    let restore_foreign_keys = connection.pragma_update(None, "foreign_keys", foreign_keys);
    result?;
    restore_legacy.context("failed to restore legacy_alter_table after Runtime upgrade")?;
    restore_foreign_keys.context("failed to restore foreign_keys after Runtime upgrade")?;
    Ok(())
}

fn needs_upgrade(connection: &Connection) -> Result<bool> {
    for table in TABLES {
        let sql: String = connection
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?1",
                [table],
                |row| row.get(0),
            )
            .with_context(|| format!("failed to inspect schema declaration for {table}"))?;
        if !declares_all_runtimes(&sql) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<String>> {
    let mut statement = connection.prepare(&format!(
        "SELECT name FROM pragma_table_info('{table}') ORDER BY cid"
    ))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(columns)
}

fn declares_all_runtimes(table_sql: &str) -> bool {
    AdapterKind::ALL_NAMES
        .iter()
        .all(|runtime| table_sql.contains(&format!("'{runtime}'")))
}

fn upgrade(connection: &mut Connection) -> Result<()> {
    // Re-inspect under the writer lock so two simultaneous opens cannot both
    // act on a stale declaration.
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut changed = false;
    for table in TABLES {
        let sql: String = transaction.query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?1",
            [table],
            |row| row.get(0),
        )?;
        if declares_all_runtimes(&sql) {
            continue;
        }
        let before_count: i64 =
            transaction.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })?;
        transaction.pragma_update(None, "legacy_alter_table", true)?;
        let objects = {
            let mut statement = transaction.prepare(
                "SELECT sql FROM sqlite_schema WHERE tbl_name=?1
                 AND type IN ('index','trigger') AND sql IS NOT NULL ORDER BY type,name",
            )?;
            statement
                .query_map([table], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let columns = table_columns(&transaction, table)?;
        let column_list = columns.join(", ");
        let declaration = table_declaration(table)?;
        let temporary = format!("runtime_upgrade_{table}");
        transaction.execute_batch(&declaration.replacen(
            &format!("CREATE TABLE {table} ("),
            &format!("CREATE TABLE {temporary} ("),
            1,
        ))?;
        transaction.execute_batch(&format!(
            "INSERT INTO {temporary} ({column_list}) SELECT {column_list} FROM {table};"
        ))?;
        let after_count: i64 =
            transaction.query_row(&format!("SELECT count(*) FROM {temporary}"), [], |row| {
                row.get(0)
            })?;
        ensure!(
            after_count == before_count,
            "Runtime vocabulary upgrade row count mismatch for {table}: expected {before_count}, copied {after_count}"
        );
        transaction.execute_batch(&format!(
            "DROP TABLE {table};
             ALTER TABLE {temporary} RENAME TO {table};"
        ))?;
        for object in objects {
            transaction.execute_batch(&object)?;
        }
        changed = true;
    }
    if changed {
        // Avoid an unscoped `PRAGMA foreign_key_check`, which scans every row
        // of multi-GB `trace_records` / `domain_items` / `item_records` tables
        // under the write lock. Exact PK-preserving copies with verified row
        // counts cannot break incoming references; validate the only rebuilt
        // table that carries an outgoing foreign key.
        let violation: Option<String> = transaction
            .query_row("PRAGMA foreign_key_check(item_session_links)", [], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(table) = violation {
            bail!("Runtime vocabulary upgrade failed foreign-key validation in {table}");
        }
    }
    transaction
        .commit()
        .context("failed to commit Runtime vocabulary upgrade")
}

/// Reuse the canonical table declaration rather than maintaining migration DDL
/// beside it. Table names here are the fixed private TABLES allowlist.
fn table_declaration(table: &str) -> Result<&'static str> {
    let start = CREATE_SCHEMA
        .find(&format!("CREATE TABLE {table} ("))
        .context("Runtime upgrade table is absent from the canonical schema")?;
    let suffix = &CREATE_SCHEMA[start..];
    let end = suffix
        .find("\n);")
        .context("Runtime upgrade table declaration is unterminated")?;
    Ok(&suffix[..end + 3])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{db::Store, public_schema::recreate_public_views};

    fn legacy(
        path: &std::path::Path,
        omitted_runtimes: &[&str],
        has_projection_revision: bool,
    ) -> Connection {
        let connection = Connection::open(path).unwrap();
        crate::storage::db::register_query_functions(&connection, 5).unwrap();
        let mut ddl = CREATE_SCHEMA.to_owned();
        for runtime in omitted_runtimes {
            ddl = ddl.replace(&format!(", '{runtime}'"), "");
        }
        connection.execute_batch(&ddl).unwrap();
        recreate_public_views(&connection).unwrap();
        // Format 5 releases with every Runtime except Kimi had adapter_revision.
        if omitted_runtimes != ["kimi"] {
            connection
                .execute_batch("ALTER TABLE trace_sources DROP COLUMN adapter_revision")
                .unwrap();
        }
        if !has_projection_revision {
            connection
                .execute_batch("ALTER TABLE trace_sources DROP COLUMN projection_revision")
                .unwrap();
        }
        connection
            .execute_batch(
                "PRAGMA user_version=5;
                 INSERT INTO trace_sources(id,adapter,path) VALUES(11,'codex','/legacy.jsonl');
                 INSERT INTO trace_records(id,source_id,seq,byte_offset,byte_length,raw_hash,parse_status)
                     VALUES(22,11,0,0,1,'fingerprint','ok');
                 INSERT INTO domain_sessions(id,runtime,native_id) VALUES(33,'codex','legacy');
                 INSERT INTO session_sources(session_id,source_id,identity_record_id) VALUES(33,11,22);
                 INSERT INTO domain_loops(id,session_id,source_id,ordinal,session_position,start_record_id)
                     VALUES(44,33,11,0,0,22);
                 INSERT INTO domain_items(id,session_id,source_id,loop_id,loop_position,semantic)
                     VALUES(55,33,11,44,0,'{\"role\":\"agent.delegation\",\"value\":{\"has_images\":false},\"evidence_strength\":\"structural\"}');
                 INSERT INTO item_records VALUES(55,22);
                 INSERT INTO item_session_links VALUES(55,'codex','child','child_session_id');
                 CREATE INDEX extra_source_index ON trace_sources(status);",
            )
            .unwrap();
        if has_projection_revision {
            // Use a non-default checkpoint to prove the table copy preserves it.
            connection
                .execute_batch("UPDATE trace_sources SET projection_revision=2 WHERE id=11;")
                .unwrap();
        }
        connection
    }

    #[test]
    fn writer_upgrades_legacy_checks_and_preserves_ids_foreign_keys_and_triggers() {
        for (omitted, has_projection_revision) in [
            (&["dsh"][..], false),
            (&["antigravity", "dsh"][..], false),
            (&["traex", "workbuddy"][..], false),
            (&["workbuddy"][..], false),
            (&["kimi"][..], false),
            (&["kimi"][..], true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("legacy.sqlite");
            drop(legacy(&path, omitted, has_projection_revision));

            let reader = Store::open_read_only(&path).unwrap();
            let before: String = reader
                .connection()
                .query_row(
                    "SELECT sql FROM sqlite_schema WHERE name='trace_sources'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!declares_all_runtimes(&before));
            drop(reader);

            let writer = Store::open(&path).unwrap();
            let db = writer.connection();
            let expected_projection_revision = if has_projection_revision { 2 } else { 1 };
            assert_eq!(
                db.query_row(
                    "SELECT adapter_revision, projection_revision FROM trace_sources WHERE id=11",
                    [],
                    |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?))
                )
                .unwrap(),
                (0, expected_projection_revision)
            );
            assert_eq!(
                db.query_row("SELECT record_id FROM records", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                22
            );
            assert_eq!(
                db.query_row("SELECT item_id FROM items", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                55
            );
            assert_eq!(
                db.query_row("SELECT loop_id FROM loops", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                44
            );
            assert!(
                db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))
                    .unwrap()
            );
            assert!(
                !db.pragma_query_value(None, "legacy_alter_table", |r| r.get::<_, bool>(0))
                    .unwrap()
            );
            db.execute_batch(
                "INSERT INTO domain_sessions(id,runtime,native_id) VALUES(66,'codex','child');
                 INSERT INTO domain_sessions(runtime,native_id) VALUES('dsh','new-dsh');
                 INSERT INTO trace_sources(adapter,path) VALUES('dsh','/new.jsonl.zstd');",
            )
            .unwrap();
            assert_all_runtime_constraints(db);
            assert_eq!(
                db.query_row(
                    "SELECT json_extract(semantic,'$.value.child_session_id') FROM items WHERE item_id=55",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                66
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name='extra_source_index'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                1
            );
            assert!(
                !db.prepare("PRAGMA foreign_key_check")
                    .unwrap()
                    .exists([])
                    .unwrap()
            );
            drop(writer);

            let reopened = Store::open(&path).unwrap();
            assert_eq!(
                reopened
                    .connection()
                    .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
                    .unwrap(),
                5
            );
        }
    }

    fn assert_all_runtime_constraints(db: &Connection) {
        for runtime in AdapterKind::ALL_NAMES {
            db.execute_batch("SAVEPOINT runtime_probe").unwrap();
            db.execute(
                "INSERT INTO domain_sessions(runtime,native_id) VALUES(?1,'new-runtime')",
                [runtime],
            )
            .unwrap();
            db.execute(
                "INSERT INTO trace_sources(adapter,path) VALUES(?1,?2)",
                [*runtime, &format!("/{runtime}.jsonl")],
            )
            .unwrap();
            db.execute("INSERT OR REPLACE INTO item_session_links(item_id,target_runtime,target_native_id,json_member) VALUES(55,?1,'new-runtime','source_session_id')", [runtime]).unwrap();
            db.execute_batch("ROLLBACK TO runtime_probe; RELEASE runtime_probe")
                .unwrap();
        }
    }

    #[test]
    fn current_database_takes_lock_free_noop_fast_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("current.sqlite");
        drop(Store::open(&path).unwrap());

        // Under `PRAGMA query_only = ON`, any write transaction or schema DDL
        // would fail. Succeeding proves `ensure_current_runtimes` performs zero
        // writes and acquires no writer lock once constraints are current.
        let mut connection = Connection::open(&path).unwrap();
        connection.pragma_update(None, "query_only", true).unwrap();
        ensure_current_runtimes(&mut connection).unwrap();
    }

    #[test]
    fn migration_failure_rolls_back_and_restores_connection_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = legacy(&dir.path().join("legacy.sqlite"), &["dsh"], false);
        // An unexpected column must fail the copy instead of silently dropping
        // data or partially upgrading only the first table.
        db.execute_batch("ALTER TABLE domain_sessions ADD COLUMN unexpected TEXT;")
            .unwrap();
        assert!(ensure_current_runtimes(&mut db).is_err());
        for table in TABLES {
            let sql: String = db
                .query_row(
                    "SELECT sql FROM sqlite_schema WHERE name=?1",
                    [table],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(!declares_all_runtimes(&sql));
        }
        assert!(
            db.pragma_query_value(None, "foreign_keys", |r| r.get::<_, bool>(0))
                .unwrap()
        );
        assert!(
            !db.pragma_query_value(None, "legacy_alter_table", |r| r.get::<_, bool>(0))
                .unwrap()
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM trace_records", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
