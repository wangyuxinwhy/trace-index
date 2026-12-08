//! Shared read-only evidence resolver backed strictly by the public SQL views
//! and physical Record verifier.
//!
//! Used by `trace-index render` so every rendered fact decodes through the exact
//! same public contract (`items`, `blobs`, `sessions`, `loops`, `records`,
//! `sources`) as `trace-index query run`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension as _, params_from_iter};
use serde::Serialize;
use serde_json::Value;

use crate::ingest::record::{InlineImage, RecordBatchVerifier, extract_inline_images};
use crate::interface::output::{Record, RecordParse, RecordSource, RecordVerification};
use crate::storage::db::{IndexingPolicy, Store, display_database_path};

/// Maximum physical Record size loaded into memory when rendering a raw Record.
pub(crate) const DEFAULT_MAX_RECORD_READ_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum decoded size per inline base64 image embedded in a report.
pub(crate) const DEFAULT_MAX_ASSET_BYTES: usize = 4 * 1024 * 1024;

/// Index provenance metadata recorded in report manifests.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct IndexIdentity {
    pub(crate) db_path: String,
    pub(crate) storage_format: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) indexing_policy: Option<IndexingPolicy>,
    pub(crate) source_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_sync: Option<String>,
}

/// Public Session metadata attached to resolved evidence items.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SessionSummary {
    pub(crate) session_id: i64,
    pub(crate) runtime: String,
    pub(crate) native_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) working_directory: Option<String>,
}

/// Bounded text resolved from the public `blobs` relation.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedText {
    pub(crate) text: String,
    pub(crate) published_bytes: usize,
    pub(crate) full_bytes: u64,
}

impl ResolvedText {
    pub(crate) const fn is_truncated(&self) -> bool {
        self.full_bytes > self.published_bytes as u64
    }
}

/// Paired `tool.output` Item linked to a calling tool invocation via
/// `$.value.call_item_id`.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedToolOutput {
    pub(crate) item_id: i64,
    pub(crate) record_ids: Vec<i64>,
    pub(crate) evidence_strength: String,
    pub(crate) text: Option<ResolvedText>,
    pub(crate) exit_code: Option<i64>,
    pub(crate) failed: Option<bool>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) runtime_truncated: Option<bool>,
}

/// One public `items` fact enriched with its Session, Loop, Blob text, and
/// optionally paired `tool.output` Items.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedItem {
    pub(crate) item_id: i64,
    pub(crate) session: SessionSummary,
    pub(crate) session_position: Option<i64>,
    pub(crate) occurred_at: Option<i64>,
    pub(crate) record_ids: Vec<i64>,
    pub(crate) role: String,
    pub(crate) evidence_strength: String,
    pub(crate) semantic_value: Value,
    pub(crate) text: Option<ResolvedText>,
    pub(crate) has_images: bool,
    pub(crate) linked_session_id: Option<i64>,
    pub(crate) paired_outputs: Vec<ResolvedToolOutput>,
}

/// One physical `records` entry with optional BLAKE3 verification and raw
/// source payload.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedRecord {
    pub(crate) record: Record,
    pub(crate) occurred_at: Option<i64>,
    pub(crate) verification: Option<RecordVerification>,
    pub(crate) payload_json: Option<Value>,
    pub(crate) payload_text: Option<String>,
    pub(crate) images: Vec<InlineImage>,
}

/// Read-only evidence resolver operating over an open [`Store`].
pub(crate) struct EvidenceResolver<'a> {
    store: &'a Store,
}

impl<'a> EvidenceResolver<'a> {
    pub(crate) const fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// Collects database identity and policy metadata for report manifests.
    pub(crate) fn index_identity(&self, db_path: &Path) -> Result<IndexIdentity> {
        let connection = self.store.connection();
        let (source_count, last_sync): (i64, Option<String>) = connection
            .query_row(
                "SELECT COUNT(*), MAX(updated_at) FROM trace_sources",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .context("failed to read index source summary")?;
        Ok(IndexIdentity {
            db_path: display_database_path(db_path),
            storage_format: self.store.storage_format()?,
            indexing_policy: self.store.indexing_policy()?,
            source_count: usize::try_from(source_count)?,
            last_sync,
        })
    }

    /// Resolves one Session's public summary metadata.
    pub(crate) fn resolve_session_summary(
        &self,
        session_id: i64,
    ) -> Result<Option<SessionSummary>> {
        self.store
            .connection()
            .query_row(
                "SELECT session_id, runtime, native_id, name, working_directory
                   FROM sessions
                  WHERE session_id = ?1",
                [session_id],
                |row| {
                    Ok(SessionSummary {
                        session_id: row.get(0)?,
                        runtime: row.get(1)?,
                        native_id: row.get(2)?,
                        name: row.get(3)?,
                        working_directory: row.get(4)?,
                    })
                },
            )
            .optional()
            .context("failed to load session summary")
    }

    /// Batch-resolves `items` rows by `item_id` using the public SQL views.
    pub(crate) fn resolve_items(
        &self,
        item_ids: &[i64],
        include_paired_outputs: bool,
    ) -> Result<BTreeMap<i64, ResolvedItem>> {
        let unique: Vec<i64> = item_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique.is_empty() {
            return Ok(BTreeMap::new());
        }

        let connection = self.store.connection();
        let mut items = BTreeMap::new();
        let mut tool_call_ids = Vec::new();
        for chunk in unique.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT i.item_id, i.session_id, s.runtime, s.native_id, s.name,
                        s.working_directory, i.loop_id, i.loop_position,
                        l.session_position, i.occurred_at, i.record_ids, i.semantic,
                        b.blob_id, b.text, length(CAST(b.text AS BLOB)), b.full_bytes
                   FROM items i
                   JOIN sessions s ON s.session_id = i.session_id
                   LEFT JOIN loops l ON l.loop_id = i.loop_id
                   LEFT JOIN blobs b ON b.blob_id = COALESCE(
                       json_extract(i.semantic, '$.value.text.blob_id'),
                       json_extract(i.semantic, '$.value.summary.blob_id')
                   )
                  WHERE i.item_id IN ({placeholders})"
            );
            let mut statement = connection.prepare(&sql)?;
            let mut rows = statement.query(params_from_iter(chunk.iter().copied()))?;
            while let Some(row) = rows.next()? {
                let item = decode_resolved_item(row)?;
                if matches!(
                    item.role.as_str(),
                    "agent.tool_call" | "agent.tool_call.shell"
                ) {
                    tool_call_ids.push(item.item_id);
                }
                items.insert(item.item_id, item);
            }
        }

        if include_paired_outputs && !tool_call_ids.is_empty() {
            attach_paired_outputs(connection, &tool_call_ids, &mut items)?;
        }

        Ok(items)
    }

    /// Batch-resolves physical `records` rows, optionally verifying BLAKE3
    /// digests and reading raw payloads via the shared handle-caching verifier.
    pub(crate) fn resolve_records(
        &self,
        record_ids: &[i64],
        verify: bool,
        capture_payload: bool,
        max_record_bytes: u64,
        max_asset_bytes: usize,
    ) -> Result<BTreeMap<i64, ResolvedRecord>> {
        let unique: Vec<i64> = record_ids
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if unique.is_empty() {
            return Ok(BTreeMap::new());
        }

        let connection = self.store.connection();
        let mut loaded = Vec::with_capacity(unique.len());
        for chunk in unique.chunks(500) {
            let placeholders = sql_placeholders(chunk.len());
            let sql = format!(
                "SELECT r.id, r.source_id, s.adapter, s.path, r.seq, r.byte_offset,
                        r.byte_length, r.raw_hash, r.parse_status, r.parse_error,
                        r.oversized, r.ts_ms
                   FROM trace_records r
                   JOIN trace_sources s ON s.id = r.source_id
                  WHERE r.id IN ({placeholders})
                  ORDER BY r.source_id, r.seq"
            );
            let mut statement = connection.prepare(&sql)?;
            let mut rows = statement.query(params_from_iter(chunk.iter().copied()))?;
            while let Some(row) = rows.next()? {
                let record = Record {
                    id: row.get(0)?,
                    source: RecordSource {
                        adapter: row.get(2)?,
                        uri: row.get(3)?,
                    },
                    seq: sql_u64(row.get(4)?, 4)?,
                    byte_offset: sql_u64(row.get(5)?, 5)?,
                    byte_length: sql_u64(row.get(6)?, 6)?,
                    raw_hash: row.get(7)?,
                    parse: RecordParse {
                        status: row.get(8)?,
                        error: row.get(9)?,
                    },
                    oversized: row.get::<_, i64>(10)? != 0,
                };
                loaded.push((record, row.get::<_, Option<i64>>(11)?));
            }
        }

        let mut verifier = RecordBatchVerifier::new();
        let mut resolved = BTreeMap::new();
        for (record, occurred_at) in loaded {
            let (verification, payload_json, payload_text, images) = if verify || capture_payload {
                let mut bytes = Vec::new();
                let want_bytes = capture_payload && record.byte_length <= max_record_bytes;
                let report = verifier.verify(&record, want_bytes.then_some(&mut bytes))?;
                let (json_val, text_val, imgs) = if want_bytes && !bytes.is_empty() {
                    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                        let imgs = extract_inline_images(&value, max_asset_bytes);
                        (Some(value), None, imgs)
                    } else {
                        (
                            None,
                            Some(String::from_utf8_lossy(&bytes).into_owned()),
                            Vec::new(),
                        )
                    }
                } else {
                    (None, None, Vec::new())
                };
                (verify.then_some(report), json_val, text_val, imgs)
            } else {
                (None, None, None, Vec::new())
            };
            resolved.insert(
                record.id,
                ResolvedRecord {
                    record,
                    occurred_at,
                    verification,
                    payload_json,
                    payload_text,
                    images,
                },
            );
        }

        Ok(resolved)
    }

    /// Resolves ordered `item_id`s in a neighborhood around `center_item_id`
    /// within its Session (equivalent to the built-in `item-context` template).
    pub(crate) fn resolve_context_around(
        &self,
        center_item_id: i64,
        window: usize,
        include_reasoning: bool,
        roles: Option<&[String]>,
        limit: usize,
    ) -> Result<Option<Vec<i64>>> {
        let connection = self.store.connection();
        let Some(session_id): Option<i64> = connection
            .query_row(
                "SELECT session_id FROM items WHERE item_id = ?1",
                [center_item_id],
                |row| row.get(0),
            )
            .optional()?
        else {
            return Ok(None);
        };

        let mut statement = connection.prepare(
            "SELECT i.item_id, json_extract(i.semantic, '$.role')
               FROM items i
               LEFT JOIN loops l ON l.loop_id = i.loop_id
              WHERE i.session_id = ?1
              ORDER BY COALESCE(l.session_position, -1),
                       COALESCE(i.loop_position, i.item_id),
                       i.item_id",
        )?;
        let mut rows = statement.query([session_id])?;
        let mut filtered = Vec::new();
        let mut center_index = None;
        while let Some(row) = rows.next()? {
            let item_id: i64 = row.get(0)?;
            let role: String = row.get(1)?;
            let keep =
                item_id == center_item_id || role_matches_filter(&role, include_reasoning, roles);
            if keep {
                if item_id == center_item_id {
                    center_index = Some(filtered.len());
                }
                filtered.push(item_id);
            }
        }
        let Some(center) = center_index else {
            return Ok(Some(Vec::new()));
        };
        let start = center.saturating_sub(window);
        let end = center.saturating_add(window + 1).min(filtered.len());
        let mut slice = filtered[start..end].to_vec();
        slice.truncate(limit);
        Ok(Some(slice))
    }

    /// Resolves ordered `item_id`s for a Session (or Loop slice), used by
    /// `<TraceContext session=...>` macro expansion and `--from-session`.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the independent loop/role/limit filter parameters of TraceContext"
    )]
    pub(crate) fn resolve_context_session(
        &self,
        session_id: i64,
        loop_pos: Option<i64>,
        from_loop: Option<i64>,
        to_loop: Option<i64>,
        include_reasoning: bool,
        roles: Option<&[String]>,
        limit: usize,
    ) -> Result<Option<Vec<i64>>> {
        let connection = self.store.connection();
        let exists: bool = connection
            .prepare("SELECT 1 FROM sessions WHERE session_id = ?1")?
            .exists([session_id])?;
        if !exists {
            return Ok(None);
        }

        let effective_from = loop_pos.or(from_loop);
        let effective_to = loop_pos.or(to_loop);
        let mut statement = connection.prepare(
            "SELECT i.item_id, json_extract(i.semantic, '$.role'), l.session_position
               FROM items i
               LEFT JOIN loops l ON l.loop_id = i.loop_id
              WHERE i.session_id = ?1
              ORDER BY COALESCE(l.session_position, -1),
                       COALESCE(i.loop_position, i.item_id),
                       i.item_id",
        )?;
        let mut rows = statement.query([session_id])?;
        let mut ids = Vec::new();
        while let Some(row) = rows.next()? {
            let item_id: i64 = row.get(0)?;
            let role: String = row.get(1)?;
            let pos: Option<i64> = row.get(2)?;
            if let Some(min_pos) = effective_from
                && pos.is_none_or(|p| p < min_pos)
            {
                continue;
            }
            if let Some(max_pos) = effective_to
                && pos.is_none_or(|p| p > max_pos)
            {
                continue;
            }
            if !role_matches_filter(&role, include_reasoning, roles) {
                continue;
            }
            ids.push(item_id);
            if ids.len() >= limit {
                break;
            }
        }
        Ok(Some(ids))
    }
}

fn role_matches_filter(role: &str, include_reasoning: bool, roles: Option<&[String]>) -> bool {
    if let Some(allowed) = roles {
        return allowed.iter().any(|candidate| candidate == role);
    }
    if role == "agent.reasoning" {
        return include_reasoning;
    }
    !role.starts_with("runtime.")
}

fn attach_paired_outputs(
    connection: &Connection,
    tool_call_ids: &[i64],
    items: &mut BTreeMap<i64, ResolvedItem>,
) -> Result<()> {
    for chunk in tool_call_ids.chunks(500) {
        let placeholders = sql_placeholders(chunk.len());
        let sql = format!(
            "SELECT o.item_id, o.occurred_at, o.record_ids, o.semantic,
                    json_extract(o.semantic, '$.value.call_item_id') AS call_item_id,
                    b.blob_id, b.text, length(CAST(b.text AS BLOB)), b.full_bytes
               FROM items o
               LEFT JOIN blobs b
                 ON b.blob_id = json_extract(o.semantic, '$.value.text.blob_id')
              WHERE json_extract(o.semantic, '$.role') = 'tool.output'
                AND json_extract(o.semantic, '$.value.call_item_id') IN ({placeholders})
              ORDER BY o.item_id"
        );
        let mut statement = connection.prepare(&sql)?;
        let mut rows = statement.query(params_from_iter(chunk.iter().copied()))?;
        while let Some(row) = rows.next()? {
            let call_item_id: i64 = row.get(4)?;
            let semantic_str: String = row.get(3)?;
            let semantic_json: Value = serde_json::from_str(&semantic_str)
                .context("failed to decode paired tool.output semantic JSON")?;
            let value = semantic_json.get("value").cloned().unwrap_or(Value::Null);
            let record_ids_str: String = row.get(2)?;
            let record_ids: Vec<i64> = serde_json::from_str(&record_ids_str).unwrap_or_default();
            let text = decode_blob_columns(row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?);
            let paired = ResolvedToolOutput {
                item_id: row.get(0)?,
                record_ids,
                evidence_strength: semantic_json
                    .get("evidence_strength")
                    .and_then(Value::as_str)
                    .unwrap_or("structural")
                    .to_owned(),
                text,
                exit_code: value.get("exit_code").and_then(Value::as_i64),
                failed: value.get("failed").and_then(Value::as_bool),
                duration_ms: value.get("duration_ms").and_then(Value::as_u64),
                runtime_truncated: value.get("runtime_truncated").and_then(Value::as_bool),
            };
            if let Some(parent) = items.get_mut(&call_item_id) {
                parent.paired_outputs.push(paired);
            }
        }
    }
    Ok(())
}

fn decode_resolved_item(row: &rusqlite::Row<'_>) -> Result<ResolvedItem> {
    let semantic_str: String = row.get(11)?;
    let semantic_json: Value =
        serde_json::from_str(&semantic_str).context("failed to decode item semantic JSON")?;
    let role = semantic_json
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("runtime.unknown")
        .to_owned();
    let evidence_strength = semantic_json
        .get("evidence_strength")
        .and_then(Value::as_str)
        .unwrap_or("structural")
        .to_owned();
    let semantic_value = semantic_json.get("value").cloned().unwrap_or(Value::Null);
    let has_images = semantic_value
        .get("has_images")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let linked_session_id = semantic_value
        .get("child_session_id")
        .or_else(|| semantic_value.get("subagent_session_id"))
        .or_else(|| semantic_value.get("source_session_id"))
        .and_then(Value::as_i64);
    let record_ids_str: String = row.get(10)?;
    let record_ids: Vec<i64> = serde_json::from_str(&record_ids_str).unwrap_or_default();
    let text = decode_blob_columns(row.get(12)?, row.get(13)?, row.get(14)?, row.get(15)?);

    Ok(ResolvedItem {
        item_id: row.get(0)?,
        session: SessionSummary {
            session_id: row.get(1)?,
            runtime: row.get(2)?,
            native_id: row.get(3)?,
            name: row.get(4)?,
            working_directory: row.get(5)?,
        },
        session_position: row.get(8)?,
        occurred_at: row.get(9)?,
        record_ids,
        role,
        evidence_strength,
        semantic_value,
        text,
        has_images,
        linked_session_id,
        paired_outputs: Vec::new(),
    })
}

fn decode_blob_columns(
    blob_id: Option<i64>,
    text: Option<String>,
    published_bytes: Option<i64>,
    full_bytes: Option<i64>,
) -> Option<ResolvedText> {
    let (Some(_blob_id), Some(text)) = (blob_id, text) else {
        return None;
    };
    let published = published_bytes
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(text.len());
    let full = full_bytes
        .and_then(|value| u64::try_from(value).ok())
        .unwrap_or(published as u64);
    Some(ResolvedText {
        text,
        published_bytes: published,
        full_bytes: full,
    })
}

fn sql_placeholders(count: usize) -> String {
    let mut out = String::with_capacity(count.saturating_mul(2));
    for idx in 0..count {
        if idx > 0 {
            out.push(',');
        }
        out.push('?');
    }
    out
}

fn sql_u64(value: i64, column: usize) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            column,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use serde_json::json;
    use tempfile::TempDir;

    use super::{DEFAULT_MAX_ASSET_BYTES, DEFAULT_MAX_RECORD_READ_BYTES, EvidenceResolver};
    use crate::indexing::indexer::{IndexOptions, sync_paths_observed};
    use crate::indexing::telemetry::{IndexTelemetry, NoopProgress};
    use crate::interface::query::{QueryBudget, query_sql};
    use crate::storage::db::Store;

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end contract test seeds, queries, resolves, and verifies records"
    )]
    fn resolver_matches_public_sql_query_contract() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let brain = root.join("brain/12345678-1234-4321-abcd-1234567890ab/.system_generated/logs");
        fs::create_dir_all(&brain).unwrap();
        let trace_path = brain.join("transcript_full.jsonl");
        let lines = [
            json!({
                "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                "status": "DONE", "created_at": "2026-01-02T00:00:00Z",
                "content": "investigate failure"
            }),
            json!({
                "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE",
                "status": "DONE", "created_at": "2026-01-02T00:00:01Z",
                "model": "test-model",
                "tool_calls": [{"name": "run_command", "args": {"CommandLine": "echo boom", "Cwd": "/tmp"}}]
            }),
            json!({
                "step_index": 2, "source": "MODEL", "type": "GENERIC",
                "status": "DONE", "created_at": "2026-01-02T00:00:02Z",
                "content": "Command exited with code 0.\n\nCommand output:\nboom"
            }),
        ];
        let content = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&trace_path, content).unwrap();

        let db_path = root.join("index.sqlite");
        let mut store = Store::open(&db_path).unwrap();
        let mut telemetry = IndexTelemetry::new();
        let mut progress = NoopProgress;
        sync_paths_observed(
            &mut store,
            std::slice::from_ref(&trace_path),
            &IndexOptions {
                rebuild: false,
                max_record_bytes: 16 * 1024 * 1024,
                max_text_bytes: 64 * 1024,
            },
            &mut telemetry,
            &mut progress,
        )
        .unwrap();
        drop(store);

        let store = Store::open_read_only(&db_path).unwrap();
        let budget = QueryBudget {
            limit: 100,
            max_cell_bytes: 64 * 1024,
            max_output_bytes: 1024 * 1024,
            timeout: Duration::from_secs(5),
        };
        let sql_report = query_sql(
            &store,
            "SELECT i.item_id, json_extract(i.semantic, '$.role') AS role,
                    json_extract(i.semantic, '$.evidence_strength') AS strength,
                    b.text AS body, b.full_bytes AS full_bytes
               FROM items i
               LEFT JOIN blobs b ON b.blob_id = COALESCE(
                   json_extract(i.semantic, '$.value.text.blob_id'),
                   json_extract(i.semantic, '$.value.summary.blob_id')
               )
              ORDER BY i.item_id",
            budget,
        )
        .unwrap();

        let ids: Vec<i64> = sql_report
            .rows
            .iter()
            .map(|row| row["item_id"].as_i64().unwrap())
            .collect();
        let resolver = EvidenceResolver::new(&store);
        let resolved_items = resolver.resolve_items(&ids, true).unwrap();
        assert_eq!(resolved_items.len(), sql_report.rows.len());

        for row in &sql_report.rows {
            let id = row["item_id"].as_i64().unwrap();
            let item = &resolved_items[&id];
            assert_eq!(item.role, row["role"].as_str().unwrap());
            assert_eq!(item.evidence_strength, row["strength"].as_str().unwrap());
            assert_eq!(
                item.text.as_ref().map(|t| t.text.as_str()),
                row["body"].as_str()
            );
            if let Some(full) = row["full_bytes"].as_u64() {
                assert_eq!(item.text.as_ref().unwrap().full_bytes, full);
            }
        }

        // Verify paired tool.output attaches cleanly via items_call_item_id.
        let tool_call = resolved_items
            .values()
            .find(|item| item.role == "agent.tool_call.shell")
            .unwrap();
        assert_eq!(tool_call.paired_outputs.len(), 1);
        assert_eq!(tool_call.paired_outputs[0].exit_code, Some(0));
        assert_eq!(tool_call.paired_outputs[0].failed, Some(false));

        // Verify physical records batch-verify cleanly.
        let rec_ids: Vec<i64> = resolved_items
            .values()
            .flat_map(|item| item.record_ids.iter().copied())
            .collect();
        let records = resolver
            .resolve_records(
                &rec_ids,
                true,
                true,
                DEFAULT_MAX_RECORD_READ_BYTES,
                DEFAULT_MAX_ASSET_BYTES,
            )
            .unwrap();
        assert!(!records.is_empty());
        assert!(
            records
                .values()
                .all(|rec| rec.verification.as_ref().unwrap().status == "verified")
        );
    }
}
