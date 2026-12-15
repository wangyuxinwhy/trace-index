//! Read-only SQL and public-schema query interface.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::{Value as SqlValue, ValueRef};
use serde::Serialize;

use super::output::{SchemaColumn, SchemaObject, SchemaReport, SqlQueryReport};
use crate::storage::db::Store;
use crate::storage::public_schema::{
    PUBLIC_RELATIONS, find_public_relation, validate_public_relations,
};

/// Execution and output limits enforced on one read-only SQL query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryBudget {
    pub limit: usize,
    pub max_cell_bytes: usize,
    pub max_output_bytes: usize,
    pub timeout: Duration,
}

/// Typed named SQL parameter value bound via `SQLite` native parameter binding.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum SqlParamValue {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
}

impl SqlParamValue {
    fn to_sqlite_value(&self) -> SqlValue {
        match self {
            Self::Null => SqlValue::Null,
            Self::Int(value) => SqlValue::Integer(*value),
            Self::Real(value) => SqlValue::Real(*value),
            Self::Text(value) => SqlValue::Text(value.clone()),
        }
    }
}

/// Parses `--params-json` and repeatable `-p key=value` CLI arguments into
/// typed SQL bind parameters.
///
/// `--params-json` preserves exact JSON types (`null`, integer, float, boolean
/// as `0`/`1`, string, or compact JSON text for arrays/objects). Repeatable
/// `--param key=value` pairs bind as text and override matching JSON keys.
///
/// # Errors
///
/// Returns an error if `--params-json` is not a valid JSON object, contains an
/// invalid parameter name, or a `--param` item is missing `=`.
pub fn parse_cli_query_params(
    params_json: Option<&str>,
    raw_params: &[String],
) -> Result<BTreeMap<String, SqlParamValue>> {
    let mut params = BTreeMap::new();
    if let Some(json_text) = params_json {
        let parsed: serde_json::Value =
            serde_json::from_str(json_text).context("--params-json must be valid JSON")?;
        let Some(object) = parsed.as_object() else {
            bail!("--params-json must be a JSON object mapping parameter names to values");
        };
        for (raw_key, value) in object {
            let key = normalize_param_name(raw_key)?;
            params.insert(key, json_to_sql_param(value)?);
        }
    }
    for entry in raw_params {
        let Some((raw_key, raw_value)) = entry.split_once('=') else {
            bail!("invalid --param {entry:?}; expected key=value");
        };
        let key = normalize_param_name(raw_key)?;
        params.insert(key, SqlParamValue::Text(raw_value.to_owned()));
    }
    Ok(params)
}

fn normalize_param_name(raw: &str) -> Result<String> {
    let trimmed = raw.trim().trim_start_matches([':', '@', '$']);
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || trimmed.as_bytes()[0].is_ascii_digit()
    {
        bail!("invalid SQL parameter name {raw:?}; use ASCII letters, digits, and '_'");
    }
    Ok(trimmed.to_owned())
}

fn json_to_sql_param(value: &serde_json::Value) -> Result<SqlParamValue> {
    match value {
        serde_json::Value::Null => Ok(SqlParamValue::Null),
        serde_json::Value::Bool(flag) => Ok(SqlParamValue::Int(i64::from(*flag))),
        serde_json::Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Ok(SqlParamValue::Int(int))
            } else if let Some(real) = number.as_f64() {
                Ok(SqlParamValue::Real(real))
            } else {
                bail!("JSON number {number} exceeds 64-bit SQLite parameter range")
            }
        }
        serde_json::Value::String(text) => Ok(SqlParamValue::Text(text.clone())),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => Ok(SqlParamValue::Text(
            serde_json::to_string(value).context("failed to encode JSON parameter value")?,
        )),
    }
}

/// Executes one read-only SQL statement with bounded rows, cell size, and time.
///
/// # Errors
///
/// Returns an error for non-read-only or multi-statement SQL, duplicate output
/// column names, timeout, or `SQLite` decoding failures.
#[cfg(test)]
pub fn query_sql(store: &Store, sql: &str, budget: QueryBudget) -> Result<SqlQueryReport> {
    query_sql_with_params(store, sql, &BTreeMap::new(), budget)
}

/// Executes one parameterized read-only SQL statement with bounded rows, cell
/// size, and time.
///
/// Parameters are bound by introspecting `SQLite`'s own prepared statement
/// parameter list (`parameter_count` / `parameter_name`). Any parameter in
/// `params` not referenced by the prepared SQL is safely ignored.
///
/// # Errors
///
/// Returns an error for non-read-only or multi-statement SQL, missing or
/// positional parameters, duplicate output column names, timeout, or `SQLite`
/// decoding failures.
pub fn query_sql_with_params(
    store: &Store,
    sql: &str,
    params: &BTreeMap<String, SqlParamValue>,
    budget: QueryBudget,
) -> Result<SqlQueryReport> {
    if sql.trim().is_empty() {
        bail!("SQL must not be empty");
    }

    let started = Instant::now();
    let timeout = budget.timeout;
    store
        .connection()
        .progress_handler(10_000, Some(move || started.elapsed() >= timeout))?;
    let result = run_query(store, sql, params, budget);
    store
        .connection()
        .progress_handler(0, None::<fn() -> bool>)?;
    match result {
        Err(error) if is_query_interrupted(&error) => {
            Err(error.context(format_timeout_diagnostic(store, sql, params, timeout)))
        }
        Err(error) if has_literal_newline_escape(sql) && is_unrecognized_token(&error) => {
            Err(error.context(
                "SQL contains a literal `\\n`; pass real newlines with `--stdin` and a quoted heredoc, or use `--file`",
            ))
        }
        Err(error) if is_fts5_query_error(&error) => {
            let format = store
                .storage_format()
                .unwrap_or(crate::storage::schema::STORAGE_FORMAT);
            let mentions_tool_call_search =
                collect_sql_identifiers(sql).contains("tool_call_search");
            let hint = if format >= 6 && mentions_tool_call_search {
                "use tool_call_search(search_query('...')) (or WHERE tool_call_search MATCH search_query('...')) for word, identifier, prefix ('foo*'), or 2+ char CJK searches over tool call inputs (supports bm25()); see 'trace-index docs get how-to/search-literals'".to_owned()
            } else if format >= 5 {
                "use item_search(search_query('...')) for word, identifier, prefix ('foo*'), or 2+ char CJK searches (supports bm25()); see 'trace-index docs get how-to/search-literals'".to_owned()
            } else if format == 4 {
                "use item_search_terms(search_query('...')) for word, identifier, or 2+ char CJK searches (supports bm25()), or item_search(trigram_query('...')) for 3+ char literal substrings; see 'trace-index docs get how-to/search-literals'".to_owned()
            } else {
                format!(
                    "this Format {format} index has only item_search (trigram, detail=none); pass 3+ char literal strings through item_search(trigram_query('...')) or build a Format {} index for term search; see 'trace-index docs get how-to/search-literals'",
                    crate::storage::schema::STORAGE_FORMAT
                )
            };
            Err(error.context(hint))
        }
        Err(error) if is_missing_schema_object_error(&error) => {
            let format = store
                .storage_format()
                .unwrap_or(crate::storage::schema::STORAGE_FORMAT);
            let hint = if format < 6 && error_mentions_tool_call_search(&error) {
                if format == 5 {
                    "tool_call_search requires Storage Format 6 (this database is Format 5); run `trace-index index sync` once to migrate in place without re-scanning sources, or narrow structurally via items".to_owned()
                } else {
                    format!(
                        "tool_call_search requires Storage Format 6 (this database is Format {format}); narrow structurally via items or build a Format {} index",
                        crate::storage::schema::STORAGE_FORMAT
                    )
                }
            } else if format >= 5 && error_mentions_item_search_terms(&error) {
                "Storage Format 5 promoted item_search_terms into item_search; use item_search(search_query('...'))".to_owned()
            } else if format < 4 && error_mentions_item_search_terms(&error) {
                format!(
                    "item_search_terms is absent in this Format {format} index; use item_search(trigram_query('...')) or narrow structurally via items and blobs, or build a Format {} index",
                    crate::storage::schema::STORAGE_FORMAT
                )
            } else {
                format_missing_schema_hint(sql, &error)
            };
            Err(error.context(hint))
        }
        result => result,
    }
}

const EXPLAIN_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_EXPLAIN_PLAN_ROWS: usize = 64;
const MAX_PLAN_FINDINGS: usize = 12;

fn format_timeout_diagnostic(
    store: &Store,
    sql: &str,
    params: &BTreeMap<String, SqlParamValue>,
    timeout: Duration,
) -> String {
    let mut message = format!(
        "query exceeded the {}-second timeout; narrow by runtime, session_id, semantic.role, or occurred_at, or estimate candidate density with COUNT or GROUP BY before fetching rows",
        timeout.as_secs_f64()
    );
    if let Some(rows) = explain_query_plan_rows(store, sql, params) {
        let findings = summarize_timeout_plan(sql, &rows);
        if !findings.is_empty() {
            message.push_str("\nQuery plan diagnostics:\n");
            for (index, finding) in findings.iter().enumerate() {
                if index > 0 {
                    message.push('\n');
                }
                message.push_str("  - ");
                message.push_str(finding);
            }
        }
    }
    message
}

/// Runs a bounded `EXPLAIN QUERY PLAN` strictly on query timeout so callers
/// receive public-level plan diagnostics without adding any overhead to normal
/// queries or exposing private storage table/index names.
fn explain_query_plan_rows(
    store: &Store,
    sql: &str,
    params: &BTreeMap<String, SqlParamValue>,
) -> Option<Vec<(i64, i64, String)>> {
    let connection = store.connection();
    let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let executing = Arc::new(AtomicBool::new(false));
    let authorizer_executing = Arc::clone(&executing);
    let started = Instant::now();

    if connection
        .progress_handler(1_000, Some(move || started.elapsed() >= EXPLAIN_TIMEOUT))
        .is_err()
    {
        return None;
    }
    if connection
        .authorizer(Some(move |context: AuthContext<'_>| {
            authorize_read_only_query(context, authorizer_executing.load(Ordering::Relaxed))
        }))
        .is_err()
    {
        let _ = connection.progress_handler(0, None::<fn() -> bool>);
        return None;
    }

    let plan = (|| -> Result<Option<Vec<(i64, i64, String)>>> {
        let mut statement = connection.prepare(&explain_sql)?;
        if !statement.readonly() {
            return Ok(None);
        }
        bind_named_parameters(&mut statement, params)?;
        executing.store(true, Ordering::Relaxed);
        let mut rows = statement.raw_query();
        let mut collected = Vec::new();
        while let Some(row) = rows.next()? {
            if collected.len() >= MAX_EXPLAIN_PLAN_ROWS {
                break;
            }
            let id: i64 = row.get(0)?;
            let parent: i64 = row.get(1)?;
            let detail: String = row.get(3)?;
            collected.push((id, parent, detail));
        }
        Ok((!collected.is_empty()).then_some(collected))
    })();

    executing.store(false, Ordering::Relaxed);
    let _ = connection.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    let _ = connection.progress_handler(0, None::<fn() -> bool>);
    plan.ok().flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanTarget<'a> {
    PublicRelation(&'static str),
    AmbiguousPublicRelation,
    Cte(&'a str),
    Subquery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallItemIdSeekStatus {
    NotApplicable,
    MissingSeek,
    Reported,
}

struct PlanSummaryContext<'a> {
    sql_identifiers: BTreeSet<String>,
    cte_names: BTreeSet<&'a str>,
    view_internal_subqueries: BTreeSet<&'a str>,
    recursive_parents: BTreeSet<i64>,
    call_item_id_seek: CallItemIdSeekStatus,
    scanned_items: bool,
    findings: Vec<String>,
    seen: BTreeSet<String>,
}

impl PlanSummaryContext<'_> {
    fn push(&mut self, finding: String) {
        if self.findings.len() < MAX_PLAN_FINDINGS && self.seen.insert(finding.clone()) {
            self.findings.push(finding);
        }
    }
}

fn is_synthetic_subquery_name(name: &str) -> bool {
    name.starts_with('(') || name.eq_ignore_ascii_case("SUBQUERY")
}

fn is_view_internal_table(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "item_records" | "session_sources" | "session_parents"
    )
}

fn collect_view_internal_subqueries(rows: &[(i64, i64, String)]) -> BTreeSet<&str> {
    let parent_by_id: BTreeMap<i64, i64> =
        rows.iter().map(|(id, parent, _)| (*id, *parent)).collect();
    let detail_by_id: BTreeMap<i64, &str> = rows
        .iter()
        .map(|(id, _, detail)| (*id, detail.as_str()))
        .collect();
    let mut children_by_parent: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for (id, parent, _) in rows {
        children_by_parent.entry(*parent).or_default().push(*id);
    }

    let mut internal = BTreeSet::new();
    for (id, parent, detail) in rows {
        let Some(name) = detail
            .strip_prefix("MATERIALIZE ")
            .or_else(|| detail.strip_prefix("CO-ROUTINE "))
            .and_then(|rest| rest.split_whitespace().next())
        else {
            continue;
        };
        if !is_synthetic_subquery_name(name) {
            continue;
        }
        // Public views (`items.record_ids`, `sessions.source_ids`, `forked_from`,
        // `delegated_from`) expand into correlated scalar subqueries backed solely
        // by private normalization tables (`item_records`, `session_sources`,
        // `session_parents`). Never surface those view-internal subqueries as
        // caller CTEs or subqueries.
        let mut under_correlated_scalar = false;
        let mut cursor = *parent;
        while let Some(&anc_detail) = detail_by_id.get(&cursor) {
            if anc_detail.starts_with("CORRELATED SCALAR SUBQUERY") {
                under_correlated_scalar = true;
                break;
            }
            let Some(&next) = parent_by_id.get(&cursor) else {
                break;
            };
            if next == cursor {
                break;
            }
            cursor = next;
        }
        if !under_correlated_scalar {
            continue;
        }

        let mut stack = vec![*id];
        let mut saw_table = false;
        let mut all_view_internal = true;
        while let Some(node) = stack.pop() {
            if let Some(children) = children_by_parent.get(&node) {
                for &child in children {
                    stack.push(child);
                    if let Some(&child_detail) = detail_by_id.get(&child)
                        && let Some(rest) = child_detail
                            .strip_prefix("SEARCH ")
                            .or_else(|| child_detail.strip_prefix("SCAN "))
                        && let Some(target) = rest.split_whitespace().next()
                    {
                        saw_table = true;
                        if !is_view_internal_table(target) {
                            all_view_internal = false;
                        }
                    }
                }
            }
        }
        if saw_table && all_view_internal {
            internal.insert(name);
        }
    }
    internal
}

fn summarize_timeout_plan(sql: &str, rows: &[(i64, i64, String)]) -> Vec<String> {
    let sql_identifiers = collect_sql_identifiers(sql);
    let view_internal_subqueries = collect_view_internal_subqueries(rows);
    let mut cte_names: BTreeSet<&str> = BTreeSet::new();
    let mut recursive_parents: BTreeSet<i64> = BTreeSet::new();

    for (_, parent, detail) in rows {
        if let Some(name) = detail
            .strip_prefix("MATERIALIZE ")
            .or_else(|| detail.strip_prefix("CO-ROUTINE "))
            .and_then(|rest| rest.split_whitespace().next())
            && !is_private_storage_name(name)
            && !is_synthetic_subquery_name(name)
            && sql_identifiers.contains(&name.to_ascii_lowercase())
        {
            cte_names.insert(name);
        }
        if detail.contains("RECURSIVE STEP") {
            recursive_parents.insert(*parent);
        }
    }

    let used_call_item_id_index = rows.iter().any(|(_, _, detail)| {
        detail.starts_with("SEARCH ") && detail.contains("items_call_item_id")
    });
    let call_item_id_seek = if sql.contains("call_item_id") && !used_call_item_id_index {
        CallItemIdSeekStatus::MissingSeek
    } else {
        CallItemIdSeekStatus::NotApplicable
    };
    let mut ctx = PlanSummaryContext {
        sql_identifiers,
        cte_names,
        view_internal_subqueries,
        recursive_parents,
        call_item_id_seek,
        scanned_items: false,
        findings: Vec::new(),
        seen: BTreeSet::new(),
    };

    for (id, _, detail) in rows {
        summarize_plan_row(*id, detail, &mut ctx);
    }
    append_sql_plan_hints(sql, &mut ctx);
    ctx.findings
}

fn summarize_plan_row(id: i64, detail: &str, ctx: &mut PlanSummaryContext<'_>) {
    if let Some(name) = detail
        .strip_prefix("MATERIALIZE ")
        .and_then(|rest| rest.split_whitespace().next())
    {
        if ctx.cte_names.contains(name) {
            if ctx.recursive_parents.contains(&id) {
                ctx.push(format!("materializes recursive CTE `{name}`"));
            } else {
                ctx.push(format!(
                    "materializes CTE `{name}` (prevents index seeks into it)"
                ));
            }
        } else if is_synthetic_subquery_name(name) && !ctx.view_internal_subqueries.contains(name) {
            ctx.push("materializes a subquery (prevents index seeks into it)".to_owned());
        }
        return;
    }

    if let Some(name) = detail
        .strip_prefix("CO-ROUTINE ")
        .and_then(|rest| rest.split_whitespace().next())
    {
        if ctx.recursive_parents.contains(&id) && ctx.cte_names.contains(name) {
            ctx.push(format!("executes recursive CTE `{name}`"));
        }
        return;
    }

    if let Some(rest) = detail.strip_prefix("SCAN ") {
        summarize_scan_row(rest, ctx);
        return;
    }

    if let Some(rest) = detail.strip_prefix("SEARCH ") {
        summarize_automatic_index_row(rest, ctx);
        return;
    }

    if let Some(clause) = detail.strip_prefix("USE TEMP B-TREE FOR ") {
        let safe_clause = clause.trim();
        if !safe_clause.is_empty()
            && safe_clause
                .bytes()
                .all(|byte| byte.is_ascii_uppercase() || byte == b' ')
        {
            ctx.push(format!("uses a temporary B-tree for {safe_clause}"));
        } else {
            ctx.push("uses a temporary B-tree for sorting or grouping".to_owned());
        }
    }
}

fn summarize_scan_row(rest: &str, ctx: &mut PlanSummaryContext<'_>) {
    if rest.contains("CONSTANT ROW") {
        return;
    }
    let is_left_join = rest.contains("LEFT-JOIN");
    let is_index_scan = rest.contains("USING INDEX") || rest.contains("USING COVERING INDEX");
    let target_token = rest.split_whitespace().next().unwrap_or_default();
    match translate_plan_target(
        target_token,
        &ctx.sql_identifiers,
        &ctx.cte_names,
        &ctx.view_internal_subqueries,
    ) {
        Some(PlanTarget::PublicRelation(relation)) => {
            if relation == "items" {
                ctx.scanned_items = true;
            }
            if relation == "items" && is_left_join {
                if ctx.call_item_id_seek == CallItemIdSeekStatus::MissingSeek {
                    ctx.call_item_id_seek = CallItemIdSeekStatus::Reported;
                    ctx.push(
                        "LEFT JOIN on `items` scanned without a `call_item_id` index seek; match with `json_extract(o.semantic, '$.value.call_item_id') = +c.item_id`"
                            .to_owned(),
                    );
                } else {
                    ctx.push("LEFT JOIN performs a full scan of `items`".to_owned());
                }
            } else if is_index_scan {
                ctx.push(format!("full index scan of `{relation}`"));
            } else {
                ctx.push(format!("full scan of `{relation}`"));
            }
        }
        Some(PlanTarget::AmbiguousPublicRelation) => {
            if is_index_scan {
                ctx.push("full index scan of a public relation".to_owned());
            } else {
                ctx.push("full scan of a public relation".to_owned());
            }
        }
        Some(PlanTarget::Cte(name)) => {
            ctx.push(format!("full scan of CTE `{name}`"));
        }
        Some(PlanTarget::Subquery) => {
            ctx.push("full scan of subquery".to_owned());
        }
        None => {}
    }
}

fn summarize_automatic_index_row(rest: &str, ctx: &mut PlanSummaryContext<'_>) {
    if !rest.contains("USING AUTOMATIC ") {
        return;
    }
    let target_token = rest.split_whitespace().next().unwrap_or_default();
    let is_left_join = rest.contains("LEFT-JOIN");
    match translate_plan_target(
        target_token,
        &ctx.sql_identifiers,
        &ctx.cte_names,
        &ctx.view_internal_subqueries,
    ) {
        Some(PlanTarget::PublicRelation("items"))
            if is_left_join && ctx.call_item_id_seek == CallItemIdSeekStatus::MissingSeek =>
        {
            ctx.call_item_id_seek = CallItemIdSeekStatus::Reported;
            ctx.push(
                "LEFT JOIN on `items` built a transient index instead of a `call_item_id` index seek; match with `json_extract(o.semantic, '$.value.call_item_id') = +c.item_id`"
                    .to_owned(),
            );
        }
        Some(PlanTarget::PublicRelation(relation)) => {
            ctx.push(format!(
                "builds a transient automatic index on `{relation}` at query time"
            ));
        }
        Some(PlanTarget::AmbiguousPublicRelation) => {
            ctx.push(
                "builds a transient automatic index on a public relation at query time".to_owned(),
            );
        }
        _ => {
            ctx.push("builds a transient automatic index at query time".to_owned());
        }
    }
}

fn append_sql_plan_hints(sql: &str, ctx: &mut PlanSummaryContext<'_>) {
    if ctx.call_item_id_seek == CallItemIdSeekStatus::MissingSeek && sql_has_left_join(sql) {
        ctx.call_item_id_seek = CallItemIdSeekStatus::Reported;
        ctx.push(
            "LEFT JOIN referencing `call_item_id` did not use a `call_item_id` index seek; match with `json_extract(o.semantic, '$.value.call_item_id') = +c.item_id`"
                .to_owned(),
        );
    }

    if ctx.scanned_items || ctx.sql_identifiers.contains("items") {
        if sql_uses_json_arrow_operator(sql) {
            ctx.push(
                "SQL uses `->`/`->>` JSON operators, which do not match `items` expression indexes; use canonical `json_extract(semantic, '$.role')` spelling"
                    .to_owned(),
            );
        }
        if sql_uses_quoted_json_path(sql) {
            ctx.push(
                "SQL uses quoted JSON path syntax (such as `'$.\"role\"'`), which does not match `items` expression indexes; use unquoted paths like `json_extract(semantic, '$.role')`"
                    .to_owned(),
            );
        }
    }
}

fn is_private_storage_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "domain_items"
            | "domain_sessions"
            | "domain_loops"
            | "trace_sources"
            | "trace_records"
            | "content_blobs"
            | "item_records"
            | "session_sources"
            | "session_parents"
            | "indexing_policy"
    ) || lower.starts_with("sqlite_")
}

fn translate_plan_target<'a>(
    token: &'a str,
    sql_identifiers: &BTreeSet<String>,
    cte_names: &BTreeSet<&'a str>,
    view_internal_subqueries: &BTreeSet<&'a str>,
) -> Option<PlanTarget<'a>> {
    if view_internal_subqueries.contains(token) {
        return None;
    }
    if is_synthetic_subquery_name(token) {
        return Some(PlanTarget::Subquery);
    }
    if let Some(&cte) = cte_names.get(token) {
        return Some(PlanTarget::Cte(cte));
    }
    match token.to_ascii_lowercase().as_str() {
        "domain_items" | "item_records" | "items" => Some(PlanTarget::PublicRelation("items")),
        "domain_sessions" | "session_sources" | "session_parents" | "sessions" => {
            Some(PlanTarget::PublicRelation("sessions"))
        }
        "domain_loops" | "loops" => Some(PlanTarget::PublicRelation("loops")),
        "trace_sources" | "sources" => Some(PlanTarget::PublicRelation("sources")),
        "trace_records" | "records" => Some(PlanTarget::PublicRelation("records")),
        "content_blobs" | "blobs" => Some(PlanTarget::PublicRelation("blobs")),
        "item_search" => Some(PlanTarget::PublicRelation("item_search")),
        "tool_call_search" => Some(PlanTarget::PublicRelation("tool_call_search")),
        "session_metadata" => Some(PlanTarget::PublicRelation("session_metadata")),
        // View aliases declared in `src/storage/public_schema.rs`.
        "i" if sql_identifiers.contains("items") => Some(PlanTarget::PublicRelation("items")),
        "b" if sql_identifiers.contains("blobs") => Some(PlanTarget::PublicRelation("blobs")),
        "r" if sql_identifiers.contains("records") => Some(PlanTarget::PublicRelation("records")),
        "l" if sql_identifiers.contains("loops") => Some(PlanTarget::PublicRelation("loops")),
        "s" if sql_identifiers.contains("sessions") && !sql_identifiers.contains("sources") => {
            Some(PlanTarget::PublicRelation("sessions"))
        }
        "s" if sql_identifiers.contains("sources") && !sql_identifiers.contains("sessions") => {
            Some(PlanTarget::PublicRelation("sources"))
        }
        "s" if sql_identifiers.contains("sessions") && sql_identifiers.contains("sources") => {
            Some(PlanTarget::AmbiguousPublicRelation)
        }
        _ => None,
    }
}

fn sql_has_left_join(sql: &str) -> bool {
    let identifiers = collect_sql_identifiers(sql);
    identifiers.contains("left") && identifiers.contains("join")
}

/// Detects `->` or `->>` operators outside SQL string literals and comments.
fn sql_uses_json_arrow_operator(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'>' => return true,
            _ => i += 1,
        }
    }
    false
}

/// Detects quoted JSON path literals (for example `'$."role"'` or `'$.value."tool_name"'`).
fn sql_uses_quoted_json_path(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                let start = i + 1;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        let literal = &sql[start..i];
                        if literal.starts_with("$.") && literal.contains(".\"") {
                            return true;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            _ => i += 1,
        }
    }
    false
}

fn is_query_interrupted(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|error| {
                matches!(
                    error,
                    rusqlite::Error::SqliteFailure(sqlite_error, _)
                        if sqlite_error.code == rusqlite::ErrorCode::OperationInterrupted
                )
            })
    })
}

fn has_literal_newline_escape(sql: &str) -> bool {
    sql.contains("\\n")
}

fn is_unrecognized_token(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("unrecognized token"))
}

fn is_fts5_query_error(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("fts5:"))
}

fn is_missing_schema_object_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let message = cause.to_string();
        message.contains("no such column:") || message.contains("no such table:")
    })
}

fn error_mentions_item_search_terms(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("item_search_terms"))
}

fn error_mentions_tool_call_search(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string().contains("tool_call_search"))
}

fn format_missing_schema_hint(sql: &str, error: &anyhow::Error) -> String {
    let is_missing_column = error
        .chain()
        .any(|cause| cause.to_string().contains("no such column:"));
    if is_missing_column {
        let identifiers = collect_sql_identifiers(sql);
        let referenced: Vec<String> = PUBLIC_RELATIONS
            .iter()
            .filter(|relation| identifiers.contains(relation.name))
            .map(|relation| {
                let columns = relation
                    .columns
                    .iter()
                    .map(|col| col.name)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}({columns})", relation.name)
            })
            .collect();
        if !referenced.is_empty() {
            return format!(
                "public columns for referenced relations: {}; inspect full details with 'trace-index schema list' or 'trace-index schema get <RELATION> --compact'",
                referenced.join("; ")
            );
        }
    }
    let relations = PUBLIC_RELATIONS
        .iter()
        .map(|relation| relation.name)
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "available public relations: {relations}; inspect columns with 'trace-index schema list' or 'trace-index schema get <RELATION> --compact'"
    )
}

fn collect_sql_identifiers(sql: &str) -> BTreeSet<String> {
    let bytes = sql.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.insert(sql[start..i].to_ascii_lowercase());
            }
            _ => i += 1,
        }
    }
    out
}

#[derive(Default)]
struct FtsAccessAudit {
    read_item_search: AtomicBool,
    read_item_search_terms: AtomicBool,
    read_tool_call_search: AtomicBool,
    called_search_query: AtomicBool,
    called_trigram_query: AtomicBool,
}

impl FtsAccessAudit {
    fn observe(&self, context: &AuthContext<'_>) {
        match context.action {
            AuthAction::Read { table_name, .. } => {
                if table_name == "item_search" {
                    self.read_item_search.store(true, Ordering::Relaxed);
                } else if table_name == "item_search_terms" {
                    self.read_item_search_terms.store(true, Ordering::Relaxed);
                } else if table_name == "tool_call_search" {
                    self.read_tool_call_search.store(true, Ordering::Relaxed);
                }
            }
            AuthAction::Function { function_name } => {
                if function_name.eq_ignore_ascii_case("search_query") {
                    self.called_search_query.store(true, Ordering::Relaxed);
                } else if function_name.eq_ignore_ascii_case("trigram_query") {
                    self.called_trigram_query.store(true, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }

    fn validate_for_format(&self, storage_format: u32) -> Result<()> {
        let read_search = self.read_item_search.load(Ordering::Relaxed);
        let read_terms = self.read_item_search_terms.load(Ordering::Relaxed);
        let read_tool_call_search = self.read_tool_call_search.load(Ordering::Relaxed);
        let used_search_query = self.called_search_query.load(Ordering::Relaxed);
        let used_trigram_query = self.called_trigram_query.load(Ordering::Relaxed);

        if storage_format >= 5 && read_search && !used_search_query {
            bail!(
                "item_search in Storage Format {storage_format} is pre-tokenized and must be queried through item_search(search_query('...')); raw MATCH expressions can silently return 0 rows (see 'trace-index docs get how-to/search-literals')"
            );
        }
        if storage_format >= 6 && read_tool_call_search && !used_search_query {
            bail!(
                "tool_call_search in Storage Format {storage_format} is pre-tokenized and must be queried through tool_call_search(search_query('...')) (or WHERE tool_call_search MATCH search_query('...')); raw MATCH expressions can silently return 0 rows (see 'trace-index docs get how-to/search-literals')"
            );
        }
        if storage_format == 4 && read_search && !read_terms && used_search_query {
            bail!(
                "in this Format 4 database, item_search uses trigram indexing and cannot be queried with search_query(...); use item_search_terms(search_query('...')) on Format 4, or rebuild into a Format {} index",
                crate::storage::schema::STORAGE_FORMAT
            );
        }
        if storage_format == 4 && read_terms && !read_search && used_trigram_query {
            bail!(
                "in this Format 4 database, item_search_terms uses term indexing and cannot be queried with trigram_query(...); use item_search_terms(search_query('...'))"
            );
        }
        Ok(())
    }
}

fn run_query(
    store: &Store,
    sql: &str,
    params: &BTreeMap<String, SqlParamValue>,
    budget: QueryBudget,
) -> Result<SqlQueryReport> {
    let storage_format = store
        .storage_format()
        .unwrap_or(crate::storage::schema::STORAGE_FORMAT);
    let executing = Arc::new(AtomicBool::new(false));
    let authorizer_executing = Arc::clone(&executing);
    let audit = Arc::new(FtsAccessAudit::default());
    let authorizer_audit = Arc::clone(&audit);
    store
        .connection()
        .authorizer(Some(move |context: AuthContext<'_>| {
            let decision =
                authorize_read_only_query(context, authorizer_executing.load(Ordering::Relaxed));
            if matches!(decision, Authorization::Allow) {
                authorizer_audit.observe(&context);
            }
            decision
        }))?;
    let result = run_authorized_query(
        store,
        sql,
        params,
        budget,
        &executing,
        &audit,
        storage_format,
    );
    store
        .connection()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    result
}

fn bind_named_parameters(
    statement: &mut rusqlite::Statement<'_>,
    params: &BTreeMap<String, SqlParamValue>,
) -> Result<()> {
    for index in 1..=statement.parameter_count() {
        let Some(raw_name) = statement.parameter_name(index) else {
            bail!(
                "positional SQL placeholder ?{index} is not supported; use named parameters (:name) with --param or --params-json"
            );
        };
        let Some(name) = raw_name.strip_prefix([':', '@', '$']) else {
            bail!(
                "positional SQL placeholder {raw_name:?} is not supported; use named parameters (:name)"
            );
        };
        if name.is_empty() || name.bytes().all(|byte| byte.is_ascii_digit()) {
            bail!(
                "positional SQL placeholder {raw_name:?} is not supported; use named parameters (:name)"
            );
        }
        let Some(value) = params.get(name) else {
            bail!(
                "missing SQL parameter {raw_name}; pass --param {name}=<VALUE> or include {name:?} in --params-json"
            );
        };
        statement.raw_bind_parameter(index, value.to_sqlite_value())?;
    }
    Ok(())
}

fn run_authorized_query(
    store: &Store,
    sql: &str,
    params: &BTreeMap<String, SqlParamValue>,
    budget: QueryBudget,
    executing: &AtomicBool,
    audit: &FtsAccessAudit,
    storage_format: u32,
) -> Result<SqlQueryReport> {
    let mut statement = store.connection().prepare(sql)?;
    if !statement.readonly() {
        bail!("only read-only SQL is allowed");
    }
    audit.validate_for_format(storage_format)?;

    let columns = statement
        .column_names()
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let unique = columns.iter().collect::<BTreeSet<_>>();
    if unique.len() != columns.len() {
        bail!("query output has duplicate column names; use SQL aliases");
    }

    bind_named_parameters(&mut statement, params)?;

    executing.store(true, Ordering::Relaxed);
    let result = (|| {
        let mut query = statement.raw_query();
        let mut output = Vec::with_capacity(budget.limit);
        let mut cells_truncated = 0;
        let mut output_bytes = 0_usize;
        let mut incomplete_reason = None;
        while output.len() < budget.limit {
            let Some(row) = query.next()? else {
                break;
            };
            let mut object = BTreeMap::new();
            let mut row_cells_truncated = 0;
            for (index, name) in columns.iter().enumerate() {
                let (value, truncated) = value_to_json(row.get_ref(index)?, budget.max_cell_bytes);
                row_cells_truncated += usize::from(truncated);
                object.insert(name.clone(), value);
            }
            let row_bytes = serde_json::to_vec(&object)?.len() + usize::from(!output.is_empty());
            if output_bytes.saturating_add(row_bytes) > budget.max_output_bytes {
                incomplete_reason = Some("output_budget".to_owned());
                break;
            }
            output_bytes += row_bytes;
            cells_truncated += row_cells_truncated;
            output.push(object);
        }

        if incomplete_reason.is_none() && query.next()?.is_some() {
            incomplete_reason = Some("row_limit".to_owned());
        }
        let complete = incomplete_reason.is_none();
        let hint = query_hint(incomplete_reason.as_deref(), cells_truncated);
        Ok(SqlQueryReport {
            complete,
            incomplete_reason,
            hint,
            returned: output.len(),
            cells_truncated,
            columns,
            rows: output,
        })
    })();
    executing.store(false, Ordering::Relaxed);
    result
}

fn query_hint(incomplete_reason: Option<&str>, cells_truncated: usize) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(reason) = incomplete_reason {
        parts.push(match reason {
        "row_limit" => "Only part of the result set was returned because the row limit was reached. Narrow the WHERE scope, aggregate before fetching rows, or continue with a stable, unique ORDER BY key; raise --limit only when the additional rows are necessary.".to_owned(),
        "output_budget" => "Only part of the result set was returned because the serialized rows reached the output budget. Return identifiers, counts, or shorter snippets first; remove large columns, narrow the WHERE scope, or continue with a stable, unique ORDER BY key before raising --max-output-bytes.".to_owned(),
        _ => "Only part of the result set was returned. Narrow the query or continue from a stable boundary before treating the result as exhaustive.".to_owned(),
        });
    }
    if cells_truncated > 0 {
        parts.push("One or more returned text or blob cells reached --max-cell-bytes and contain prefixes only. Do not treat those cell values as complete; project shorter snippets or fetch only selected identifiers with a larger cell budget.".to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Bounds user SQL to reading the index and tool-selected metadata store.
///
/// Reading is unrestricted, including the private storage tables behind the
/// public Relations. They hold local data the caller owns. The
/// declared public Relations remain the stable contract; private tables are free to
/// change with the storage format.
///
/// User SQL cannot select another database or modify either selected store.
/// `ATTACH` is the one that matters: read-only open flags do not stop it, and
/// it would reach any `SQLite` file on disk.
fn authorize_read_only_query(context: AuthContext<'_>, executing: bool) -> Authorization {
    match context.action {
        AuthAction::Select
        | AuthAction::Function { .. }
        | AuthAction::Recursive
        | AuthAction::Read { .. } => Authorization::Allow,
        AuthAction::Pragma {
            pragma_name: "data_version",
            pragma_value: None,
        } if executing => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

fn value_to_json(value: ValueRef<'_>, max_bytes: usize) -> (serde_json::Value, bool) {
    match value {
        ValueRef::Null => (serde_json::Value::Null, false),
        ValueRef::Integer(value) => (serde_json::json!(value), false),
        ValueRef::Real(value) => (serde_json::json!(value), false),
        ValueRef::Text(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            let (text, truncated) = truncate_utf8(&text, max_bytes);
            (serde_json::Value::String(text.to_owned()), truncated)
        }
        ValueRef::Blob(bytes) => {
            let visible = &bytes[..bytes.len().min(max_bytes)];
            let mut hex = String::with_capacity(visible.len().saturating_mul(2));
            for byte in visible {
                use std::fmt::Write as _;
                write!(&mut hex, "{byte:02x}").expect("writing to String cannot fail");
            }
            (
                serde_json::json!({
                    "encoding": "hex",
                    "byte_length": bytes.len(),
                    "value": hex,
                }),
                visible.len() != bytes.len(),
            )
        }
    }
}

fn truncate_utf8(value: &str, max_bytes: usize) -> (&str, bool) {
    if value.len() <= max_bytes {
        return (value, false);
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    (&value[..boundary], true)
}

/// Renders a query report as tab-separated values with a header row.
///
/// Cell strings escape `\`, `\t`, `\n`, and `\r` so every returned row stays
/// strictly one physical line with `columns.len() - 1` tab delimiters.
///
/// # Errors
///
/// Returns an error if writing to `output` or serializing a structured cell
/// fails.
pub(crate) fn write_query_tsv(report: &SqlQueryReport, output: &mut impl Write) -> Result<()> {
    for (index, column) in report.columns.iter().enumerate() {
        if index > 0 {
            output.write_all(b"\t").context("failed to write TSV tab")?;
        }
        write_escaped_tsv_str(output, column)?;
    }
    output
        .write_all(b"\n")
        .context("failed to write TSV header newline")?;

    for row in &report.rows {
        for (index, column) in report.columns.iter().enumerate() {
            if index > 0 {
                output.write_all(b"\t").context("failed to write TSV tab")?;
            }
            if let Some(value) = row.get(column) {
                write_tsv_value(output, value)?;
            }
        }
        output
            .write_all(b"\n")
            .context("failed to write TSV row newline")?;
    }
    Ok(())
}

/// Builds a stderr notice when TSV output is incomplete or truncated.
pub(crate) fn format_tsv_truncation_notice(report: &SqlQueryReport) -> Option<String> {
    if report.complete && report.cells_truncated == 0 {
        return None;
    }
    let mut details = Vec::new();
    if let Some(reason) = &report.incomplete_reason {
        details.push(format!("reason={reason}"));
    }
    details.push(format!("returned={}", report.returned));
    if report.cells_truncated > 0 {
        details.push(format!("cells_truncated={}", report.cells_truncated));
    }
    let prefix = if report.complete {
        "notice: TSV output contains truncated cells"
    } else {
        "notice: TSV output is incomplete"
    };
    let mut message = format!("{prefix} ({})", details.join(", "));
    if let Some(hint) = &report.hint {
        message.push_str(". ");
        message.push_str(hint);
    }
    Some(message)
}

fn write_tsv_value(output: &mut impl Write, value: &serde_json::Value) -> Result<()> {
    match value {
        serde_json::Value::Null => Ok(()),
        serde_json::Value::Bool(flag) => {
            write!(output, "{flag}").context("failed to write TSV boolean")
        }
        serde_json::Value::Number(number) => {
            write!(output, "{number}").context("failed to write TSV number")
        }
        serde_json::Value::String(text) => write_escaped_tsv_str(output, text),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            let encoded =
                serde_json::to_string(value).context("failed to serialize structured TSV cell")?;
            write_escaped_tsv_str(output, &encoded)
        }
    }
}

fn write_escaped_tsv_str(output: &mut impl Write, text: &str) -> Result<()> {
    let mut start = 0;
    for (index, byte) in text.bytes().enumerate() {
        let escaped: &[u8] = match byte {
            b'\\' => br"\\",
            b'\t' => br"\t",
            b'\n' => br"\n",
            b'\r' => br"\r",
            _ => continue,
        };
        if index > start {
            output
                .write_all(&text.as_bytes()[start..index])
                .context("failed to write TSV text")?;
        }
        output
            .write_all(escaped)
            .context("failed to write escaped TSV byte")?;
        start = index + 1;
    }
    if start < text.len() {
        output
            .write_all(&text.as_bytes()[start..])
            .context("failed to write TSV text tail")?;
    }
    Ok(())
}

/// Describes the stable public SQL relations.
///
/// An empty `requested` slice lists all public relations without columns; a
/// non-empty slice validates every name and returns each requested relation's
/// columns in caller order (deduplicating repeated names).
///
/// # Errors
///
/// Returns an error if any requested relation is unknown or the public
/// relations in the database do not match the compiled contract.
pub fn public_schema(
    store: &Store,
    requested: &[&str],
    include_descriptions: bool,
) -> Result<SchemaReport> {
    validate_public_relations(store.connection(), store.storage_format()?)?;
    describe_schema(requested, include_descriptions)
}

/// Describes declarations without opening or creating any database.
///
/// # Errors
/// Returns an error for an unknown relation name.
pub(crate) fn describe_schema(
    requested: &[&str],
    include_descriptions: bool,
) -> Result<SchemaReport> {
    if requested.is_empty() {
        let objects = PUBLIC_RELATIONS
            .iter()
            .map(|relation| SchemaObject {
                name: relation.name.to_owned(),
                description: include_descriptions.then(|| relation.description.trim().to_owned()),
                columns: Vec::new(),
            })
            .collect();
        return Ok(SchemaReport { objects });
    }

    let mut seen = BTreeSet::new();
    let mut objects = Vec::with_capacity(requested.len());
    for &name in requested {
        let Some(relation) = find_public_relation(name) else {
            bail!(
                "unknown public relation {name:?}\n\
                 Hint: run `trace-index schema list` to discover valid public relation names"
            );
        };
        if !seen.insert(relation.name) {
            continue;
        }
        let columns = relation
            .columns
            .iter()
            .map(|column| SchemaColumn {
                name: column.name.to_owned(),
                data_type: column.data_type.to_owned(),
                nullable: column.nullable,
                // The Semantic object advertises the role vocabulary from
                // the domain declaration so callers do not have to infer
                // it from whichever roles happen to exist in one index.
                description: include_descriptions.then(|| match column.name {
                    "semantic" => format!(
                        "{} {}",
                        column.description.trim(),
                        crate::domain::describe_semantic_roles()
                    ),
                    _ => column.description.trim().to_owned(),
                }),
            })
            .collect();
        objects.push(SchemaObject {
            name: relation.name.to_owned(),
            description: include_descriptions.then(|| relation.description.trim().to_owned()),
            columns,
        });
    }
    Ok(SchemaReport { objects })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tempfile::tempdir;

    use super::{QueryBudget, public_schema, query_sql};
    use crate::storage::db::Store;

    const TEST_BUDGET: QueryBudget = QueryBudget {
        limit: 10,
        max_cell_bytes: 1024,
        max_output_bytes: 64 * 1024,
        timeout: Duration::from_secs(1),
    };

    fn insert_search_fixture(store: &Store) {
        store
            .connection()
            .execute_batch(
                "INSERT INTO trace_sources(id, adapter, path)
                 VALUES (1, 'codex', '/tmp/session.jsonl');
                 INSERT INTO trace_records(
                     id, source_id, seq, byte_offset, byte_length, raw_hash,
                     native_type, parse_status
                 ) VALUES (1, 1, 0, 0, 100, 'hash', 'response_item/message', 'ok');
                 INSERT INTO domain_sessions(id, runtime, native_id)
                 VALUES (1, 'codex', 'session-fixture');
                 INSERT INTO session_sources(session_id, source_id, identity_record_id)
                 VALUES (1, 1, 1);
                 INSERT INTO domain_loops(
                     id, session_id, source_id, ordinal, session_position, start_record_id
                 ) VALUES (1, 1, 1, 0, 0, 1);
                 INSERT INTO content_blobs(id, hash, text, full_bytes, estimated_tokens)
                 VALUES (
                     1, X'00', 'AgentFriendly 讨论智能体使用和知识索引', 52, 20
                 );
                 INSERT INTO domain_items(
                     id, session_id, source_id, loop_id, loop_position,
                     semantic
                 ) VALUES (
                     1, 1, 1, 1, 0,
                     json('{\"role\":\"human.request\",\"value\":{\"text\":{\"blob_id\":1},\"has_images\":false},\"evidence_strength\":\"structural\"}')
                 );
                 INSERT INTO item_records(item_id, record_id) VALUES (1, 1);
                 INSERT INTO item_search(rowid, text)
                 VALUES (1, 'agentfriendly agent friendly a1b2c3d4e5 讨论 论智 智能 能体 体使 使用 用和 和知 知识 识索 索引');",
            )
            .expect("insert search fixture");
    }

    #[test]
    fn exposes_public_views_and_bounded_read_only_sql() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");

        let schema = public_schema(&store, &[], true).expect("public schema");
        assert!(schema.objects.iter().any(|object| object.name == "items"));
        assert!(schema.objects.iter().any(|object| object.name == "loops"));
        assert!(schema.objects.iter().any(|object| object.name == "blobs"));
        assert!(
            schema
                .objects
                .iter()
                .all(|object| object.columns.is_empty())
        );

        let report = query_sql(
            &store,
            "SELECT '中文abc' AS text UNION ALL SELECT 'second'",
            QueryBudget {
                limit: 1,
                max_cell_bytes: 4,
                ..TEST_BUDGET
            },
        )
        .expect("query");
        assert!(!report.complete);
        assert_eq!(report.incomplete_reason.as_deref(), Some("row_limit"));
        assert!(
            report
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("stable, unique ORDER BY key"))
        );
        assert_eq!(report.returned, 1);
        assert_eq!(report.cells_truncated, 1);
        assert_eq!(report.rows[0]["text"], "中");
    }

    #[test]
    fn bounds_total_serialized_row_bytes() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");

        let report = query_sql(
            &store,
            "SELECT 'abcdefghijklmnopqrstuvwxyz' AS text",
            QueryBudget {
                max_output_bytes: 16,
                ..TEST_BUDGET
            },
        )
        .expect("query");
        assert!(!report.complete);
        assert_eq!(report.incomplete_reason.as_deref(), Some("output_budget"));
        assert!(
            report
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("shorter snippets"))
        );
        assert_eq!(report.returned, 0);
        assert_eq!(report.cells_truncated, 0);
    }

    #[test]
    fn explains_cell_truncation_even_when_every_row_was_returned() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");

        let report = query_sql(
            &store,
            "SELECT 'abcdefghijklmnopqrstuvwxyz' AS text",
            QueryBudget {
                max_cell_bytes: 8,
                ..TEST_BUDGET
            },
        )
        .expect("query");
        assert!(report.complete);
        assert!(report.incomplete_reason.is_none());
        assert_eq!(report.cells_truncated, 1);
        assert!(
            report
                .hint
                .as_deref()
                .is_some_and(|hint| hint.contains("prefixes only"))
        );
    }

    #[test]
    fn rejects_writes_and_duplicate_columns() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");

        assert!(query_sql(&store, "DELETE FROM items", TEST_BUDGET).is_err());
        assert!(query_sql(&store, "SELECT 1 AS value, 2 AS value", TEST_BUDGET).is_err());

        let syntax_error =
            query_sql(&store, "SELECT \\", TEST_BUDGET).expect_err("reject malformed SQL");
        assert!(!format!("{syntax_error:#}").contains("exactly one statement"));

        let escaped_newline = query_sql(&store, "SELECT 1\\nSELECT 2", TEST_BUDGET)
            .expect_err("reject literal newline escape");
        let message = format!("{escaped_newline:#}");
        assert!(message.contains("literal `\\n`"), "{message}");
        assert!(message.contains("--stdin"), "{message}");
        assert!(message.contains("--file"), "{message}");
    }

    #[test]
    fn reads_storage_tables_but_refuses_to_leave_the_database() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");
        insert_search_fixture(&store);

        let run = |sql: &str| query_sql(&store, sql, TEST_BUDGET);

        // Storage tables are readable: they hold the caller's own Trace data,
        // and the public Relations are a contract rather than an access wall.
        let items = run("SELECT COUNT(*) AS n FROM items").expect("read storage table");
        assert_eq!(items.rows[0]["n"], 1);
        let schema = run("SELECT COUNT(*) AS n FROM sqlite_master").expect("read schema table");
        assert!(schema.rows[0]["n"].as_i64().is_some_and(|n| n > 0));

        // COUNT(*) over a named common table expression is the shape the
        // lineage walk in the docs produces, and it used to be denied.
        let counted = run("WITH x AS (SELECT item_id FROM items) SELECT COUNT(*) AS n FROM x")
            .expect("count over cte");
        assert_eq!(counted.rows[0]["n"], 1);

        // A CTE may shadow a storage table name without changing anything.
        let shadowed = run("WITH items AS (SELECT 1 AS a) SELECT COUNT(*) AS n FROM items")
            .expect("count over shadowing cte");
        assert_eq!(shadowed.rows[0]["n"], 1);

        // Leaving this database stays denied. Read-only open flags do not stop
        // ATTACH, so the authorizer is the only thing that does.
        let other = directory.path().join("other.sqlite");
        Store::open(&other).expect("second database");
        let attach = run(&format!("ATTACH '{}' AS other", other.display()))
            .expect_err("refuse to attach another database");
        assert!(format!("{attach:#}").contains("not authorized"));
        assert!(run("SELECT load_extension('x')").is_err());
    }

    #[test]
    fn explains_query_timeouts_with_recovery_guidance() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");

        let timeout = query_sql(
            &store,
            "WITH RECURSIVE counter(value) AS (
                 VALUES(1)
                 UNION ALL
                 SELECT value + 1 FROM counter WHERE value < 1000000
             )
             SELECT SUM(value) FROM counter",
            QueryBudget {
                timeout: Duration::ZERO,
                ..TEST_BUDGET
            },
        )
        .expect_err("interrupt long query");
        let message = format!("{timeout:#}");
        assert!(message.contains("0-second timeout"), "{message}");
        assert!(message.contains("runtime"), "{message}");
        assert!(message.contains("session_id"), "{message}");
        assert!(message.contains("semantic.role"), "{message}");
        assert!(message.contains("occurred_at"), "{message}");
        assert!(message.contains("COUNT or GROUP BY"), "{message}");
        assert!(!message.contains("project"), "{message}");
        assert!(!message.contains("actor"), "{message}");
        assert!(message.contains("Query plan diagnostics:"), "{message}");
        assert!(message.contains("counter"), "{message}");
        assert_no_private_storage_names(&message);
    }

    fn assert_no_private_storage_names(message: &str) {
        for forbidden in [
            "domain_items",
            "domain_sessions",
            "domain_loops",
            "trace_sources",
            "trace_records",
            "content_blobs",
            "sqlite_autoindex_",
            "items_call_item_id",
            "items_role",
            "SCAN i",
        ] {
            assert!(
                !message.contains(forbidden),
                "timeout diagnostic leaked private name {forbidden:?}: {message}"
            );
        }
    }

    #[test]
    fn timeout_diagnostic_translates_plan_to_public_findings_without_leaking_storage_names() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");
        insert_search_fixture(&store);

        let mut params = std::collections::BTreeMap::new();
        params.insert(
            "role".to_owned(),
            super::SqlParamValue::Text("human.request".to_owned()),
        );
        let timeout = super::query_sql_with_params(
            &store,
            "WITH RECURSIVE
                 spin(n) AS (
                     VALUES(1)
                     UNION ALL
                     SELECT n + 1 FROM spin WHERE n < 1000000
                 ),
                 recent AS MATERIALIZED (
                     SELECT item_id, semantic FROM items
                 )
             SELECT COUNT(*) AS n
               FROM recent r1
               JOIN spin s
              WHERE json_extract(r1.semantic, '$.role') = :role",
            &params,
            QueryBudget {
                timeout: Duration::ZERO,
                ..TEST_BUDGET
            },
        )
        .expect_err("interrupt materialized CTE query");
        let message = format!("{timeout:#}");
        assert!(message.contains("Query plan diagnostics:"), "{message}");
        assert!(message.contains("materializes CTE `recent`"), "{message}");
        assert!(message.contains("full scan of `items`"), "{message}");
        assert!(!message.contains("project"), "{message}");
        assert!(!message.contains("actor"), "{message}");
        assert_no_private_storage_names(&message);

        // Verify expression-index cliff and LEFT JOIN call_item_id hints on translated plans.
        let unindexed_join_sql = "SELECT c.item_id
             FROM items c
             LEFT JOIN items o
               ON json_extract(o.semantic, '$.\"role\"') = 'tool.output'
              AND json_extract(o.semantic, '$.value.call_item_id') = c.item_id
            WHERE c.semantic->>'$.role' = 'agent.tool_call'
            ORDER BY c.loop_position DESC";
        let join_rows = super::explain_query_plan_rows(
            &store,
            unindexed_join_sql,
            &std::collections::BTreeMap::new(),
        )
        .expect("explain unindexed join");
        let join_findings =
            super::summarize_timeout_plan(unindexed_join_sql, &join_rows).join("\n");
        assert!(
            join_findings.contains("full scan of `items`"),
            "{join_findings}"
        );
        assert!(join_findings.contains("= +c.item_id"), "{join_findings}");
        assert!(join_findings.contains("`->`/`->>`"), "{join_findings}");
        assert!(
            join_findings.contains("quoted JSON path"),
            "{join_findings}"
        );
        assert!(
            join_findings.contains("temporary B-tree"),
            "{join_findings}"
        );
        assert_no_private_storage_names(&join_findings);

        // Selecting view-derived columns (`items.record_ids`, `sessions.source_ids`)
        // expands to internal correlated scalar subqueries (`(subquery-N)` over
        // `item_records`/`session_sources`); those must never appear as caller CTEs
        // or `(subquery-N)` findings, and ambiguous `s` aliases must never emit
        // non-relation labels like `sessions/sources`.
        let view_columns_sql = "SELECT i.item_id, i.record_ids, s.source_ids, s.name, src.locator
             FROM items i
             JOIN sessions s ON s.session_id = i.session_id
             JOIN sources src ON src.source_id = json_extract(s.source_ids, '$[0]')
            ORDER BY length(i.semantic) DESC
            LIMIT 5";
        let view_rows = super::explain_query_plan_rows(
            &store,
            view_columns_sql,
            &std::collections::BTreeMap::new(),
        )
        .expect("explain view columns query");
        let view_findings = super::summarize_timeout_plan(view_columns_sql, &view_rows).join("\n");
        assert!(
            !view_findings.contains("subquery-"),
            "view-internal correlated subquery leaked into findings: {view_findings}"
        );
        assert!(
            !view_findings.contains("CTE"),
            "view-internal subquery mislabeled as CTE: {view_findings}"
        );
        assert!(
            !view_findings.contains("sessions/sources"),
            "ambiguous alias emitted fake relation label: {view_findings}"
        );
        assert_no_private_storage_names(&view_findings);
    }

    #[test]
    fn exposes_regex_functions_on_read_write_and_read_only_connections() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");
        insert_search_fixture(&store);
        drop(store);

        let reader = Store::open_read_only(&database).expect("open read-only store");
        let report = query_sql(
            &reader,
            "SELECT i.item_id,
                    regexp_extract(b.text, '([A-Z][a-z]+)([A-Z][a-z]+)', 2) AS second_word,
                    regexp_extract_all(b.text, '[A-Z][a-z]+') AS title_words
               FROM items i
               JOIN blobs b ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
              WHERE b.text REGEXP 'Agent[A-Z][a-z]+'",
            TEST_BUDGET,
        )
        .expect("query regex functions read-only");
        assert_eq!(report.returned, 1);
        assert_eq!(report.rows[0]["item_id"], 1);
        assert_eq!(report.rows[0]["second_word"], "Friendly");
        assert_eq!(report.rows[0]["title_words"], r#"["Agent","Friendly"]"#);
    }

    #[test]
    fn fractional_timeout_diagnostics_preserve_the_limit_and_query_recovery() {
        let directory = tempdir().expect("temp directory");
        let store = Store::open(&directory.path().join("index.sqlite")).expect("open store");
        for (limit, seconds) in [
            (Duration::from_millis(1), "0.001"),
            (Duration::from_millis(10), "0.01"),
        ] {
            let error = query_sql(
                &store,
                "WITH RECURSIVE counter(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM counter) SELECT SUM(n) FROM counter",
                QueryBudget {
                    max_output_bytes: 4096,
                    timeout: limit,
                    ..TEST_BUDGET
                },
            ).expect_err("interrupt unbounded recursion");
            let message = format!("{error:#}");
            assert!(
                message.starts_with(&format!("query exceeded the {seconds}-second timeout;")),
                "{message}"
            );
            assert_eq!(message.matches("query exceeded").count(), 1);
            let recovered = query_sql(
                &store,
                "SELECT 1 AS n",
                QueryBudget {
                    max_output_bytes: 4096,
                    ..TEST_BUDGET
                },
            )
            .expect("connection recovered after interruption");
            assert_eq!(recovered.rows[0]["n"], 1);
        }
    }

    #[test]
    fn filters_public_schema_to_one_named_view() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");

        let schema = public_schema(&store, &["items"], true).expect("filtered schema");
        assert_eq!(schema.objects.len(), 1);
        assert_eq!(schema.objects[0].name, "items");
        assert_eq!(
            schema.objects[0]
                .columns
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>(),
            [
                "item_id",
                "session_id",
                "loop_id",
                "loop_position",
                "occurred_at",
                "record_ids",
                "semantic",
            ]
        );
        assert!(schema.objects[0].columns.iter().all(|column| {
            !column.data_type.is_empty()
                && column
                    .description
                    .as_deref()
                    .is_some_and(|description| !description.is_empty())
        }));
        let item_id = schema.objects[0]
            .columns
            .iter()
            .find(|column| column.name == "item_id")
            .expect("item_id contract");
        assert_eq!(item_id.data_type, "INTEGER");
        assert!(!item_id.nullable);
        let unknown =
            public_schema(&store, &["missing"], true).expect_err("reject unknown relation");
        assert!(unknown.to_string().contains("trace-index schema list"));

        let multi = public_schema(&store, &["items", "sessions", "items"], false)
            .expect("multi-relation schema");
        assert_eq!(
            multi
                .objects
                .iter()
                .map(|object| object.name.as_str())
                .collect::<Vec<_>>(),
            ["items", "sessions"]
        );
        assert!(
            multi
                .objects
                .iter()
                .all(|object| object.description.is_none())
        );
        assert!(
            multi
                .objects
                .iter()
                .all(|object| !object.columns.is_empty())
        );
        assert!(
            public_schema(&store, &["sessions", "missing"], false).is_err(),
            "unknown relation in a multi-relation request must fail"
        );
    }

    #[test]
    fn exposes_term_candidates_through_item_search_and_blocks_raw_match_or_trigram() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");
        insert_search_fixture(&store);

        let schema = public_schema(&store, &["item_search"], true).expect("search schema");
        assert_eq!(schema.objects.len(), 1);
        assert_eq!(schema.objects[0].name, "item_search");
        assert_eq!(
            schema.objects[0]
                .columns
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>(),
            ["text"]
        );
        assert!(schema.objects[0].columns[0].nullable);

        // 2-character CJK + bm25() on Format 5 item_search.
        let cjk2 = query_sql(
            &store,
            "SELECT rowid, text, bm25(item_search) AS score
               FROM item_search(search_query('索引'))
              ORDER BY score",
            TEST_BUDGET,
        )
        .expect("query 2-char CJK");
        assert_eq!(cjk2.returned, 1);
        assert_eq!(cjk2.rows[0]["rowid"], 1);
        assert!(cjk2.rows[0]["text"].is_null());
        assert!(cjk2.rows[0]["score"].is_number());

        // 3+ character CJK requires exact adjacency ("智能 能体"), rejecting non-adjacent chars.
        let cjk_phrase = query_sql(
            &store,
            "SELECT rowid FROM item_search(search_query('智能体使用'))",
            TEST_BUDGET,
        )
        .expect("query 5-char CJK phrase");
        assert_eq!(cjk_phrase.returned, 1);

        let cjk_nonadjacent = query_sql(
            &store,
            "SELECT rowid FROM item_search(search_query('智能索引'))",
            TEST_BUDGET,
        )
        .expect("query non-adjacent 4-char CJK");
        assert_eq!(cjk_nonadjacent.returned, 0);

        // Prefix query (`a1b2c3*`) matches full token `a1b2c3d4e5`.
        let prefix = query_sql(
            &store,
            "SELECT rowid FROM item_search(search_query('a1b2c3*'))",
            TEST_BUDGET,
        )
        .expect("prefix query");
        assert_eq!(prefix.returned, 1);

        // Split camelCase identifier + mixed CJK & English multi-word query.
        let mixed = query_sql(
            &store,
            "SELECT i.item_id, b.text
               FROM item_search(search_query('friendly 知识')) t
               JOIN items i ON i.item_id = t.rowid
               JOIN blobs b
                 ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')",
            TEST_BUDGET,
        )
        .expect("query mixed split identifier and 2-char CJK");
        assert_eq!(mixed.returned, 1);
        assert_eq!(mixed.rows[0]["item_id"], 1);

        // Raw MATCH without search_query() is rejected at prepare time on Format 5.
        let raw_match = query_sql(
            &store,
            "SELECT rowid FROM item_search WHERE item_search MATCH 'friendly'",
            TEST_BUDGET,
        )
        .expect_err("reject raw MATCH without search_query on Format 5");
        assert!(
            format!("{raw_match:#}").contains("item_search(search_query('...'))"),
            "{raw_match:#}"
        );

        // trigram_query() is rejected cleanly on Format 5.
        let legacy_fn = query_sql(&store, "SELECT trigram_query('智能体使用')", TEST_BUDGET)
            .expect_err("reject trigram_query on Format 5");
        assert!(
            format!("{legacy_fn:#}").contains("Storage Format 5"),
            "{legacy_fn:#}"
        );

        // Querying removed item_search_terms gives a Format 5 migration hint.
        let legacy_table = query_sql(
            &store,
            "SELECT rowid FROM item_search_terms(search_query('索引'))",
            TEST_BUDGET,
        )
        .expect_err("item_search_terms removed in Format 5");
        assert!(
            format!("{legacy_table:#}").contains("promoted item_search_terms into item_search"),
            "{legacy_table:#}"
        );
    }

    #[test]
    fn keeps_candidate_generation_separate_from_exact_matching() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");
        insert_search_fixture(&store);

        let candidates = query_sql(
            &store,
            "SELECT rowid FROM item_search(search_query('agentfriendly'))",
            TEST_BUDGET,
        )
        .expect("query case-folded candidates");
        assert_eq!(candidates.returned, 1);

        let exact = query_sql(
            &store,
            "SELECT i.item_id
               FROM item_search(search_query('agentfriendly')) c
               JOIN items i ON i.item_id = c.rowid
               JOIN blobs b
                 ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
              WHERE instr(b.text, 'agentfriendly') > 0",
            TEST_BUDGET,
        )
        .expect("post-check exact text");
        assert_eq!(exact.returned, 0);
    }

    #[test]
    fn enforces_cross_format_search_guards_on_format_3_and_format_4_readers() {
        let directory = tempdir().expect("temp directory");

        // Format 4 read-only fixture: item_search is trigram, item_search_terms is unicode61.
        let format4_db = directory.path().join("format4.sqlite");
        let store4 = Store::open(&format4_db).expect("open store");
        insert_search_fixture(&store4);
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
                 INSERT INTO item_search(rowid, text) VALUES (1, 'AgentFriendly 讨论智能体使用和知识索引');
                 INSERT INTO item_search_terms(rowid, text) VALUES (1, 'agentfriendly agent friendly 讨论 论智 智能 能体 体使 使用 用和 和知 知识 识索 索引');
                 PRAGMA user_version = 4;",
            )
            .expect("downgrade to format 4");
        drop(store4);

        let reader4 = Store::open_read_only(&format4_db).expect("open format 4 read-only");
        // Calling search_query on Format 4's trigram item_search must fail loudly (never silent 0 rows).
        let mismatch = query_sql(
            &reader4,
            "SELECT rowid FROM item_search(search_query('智能体'))",
            TEST_BUDGET,
        )
        .expect_err("reject search_query on Format 4 trigram item_search");
        assert!(
            format!("{mismatch:#}").contains("item_search_terms(search_query('...'))"),
            "{mismatch:#}"
        );
        // Valid Format 4 queries on both tables continue working.
        assert_eq!(
            query_sql(
                &reader4,
                "SELECT rowid FROM item_search_terms(search_query('索引'))",
                TEST_BUDGET,
            )
            .expect("valid format 4 term query")
            .returned,
            1
        );
        assert_eq!(
            query_sql(
                &reader4,
                "SELECT rowid FROM item_search(trigram_query('智能体使用'))",
                TEST_BUDGET,
            )
            .expect("valid format 4 trigram query")
            .returned,
            1
        );

        // Format 3 read-only fixture: only trigram item_search exists.
        let format3_db = directory.path().join("format3.sqlite");
        let store3 = Store::open(&format3_db).expect("open store");
        insert_search_fixture(&store3);
        store3
            .connection()
            .execute_batch(
                "DROP TRIGGER delete_tool_call_search_after_item_delete;
                 DROP TABLE tool_call_search;
                 DROP TABLE item_search;
                 CREATE VIRTUAL TABLE item_search USING fts5(
                     text, content = '', tokenize = 'trigram', detail = 'none', contentless_delete = 1
                 );
                 INSERT INTO item_search(rowid, text) VALUES (1, 'AgentFriendly 讨论智能体使用和知识索引');
                 DROP VIEW blobs;
                 CREATE VIEW blobs AS
                 SELECT b.id AS \"blob_id\",
                        b.text AS \"text\",
                        b.full_bytes AS \"full_bytes\",
                        b.estimated_tokens AS \"estimated_tokens\"
                 FROM content_blobs b;
                 PRAGMA user_version = 3;",
            )
            .expect("downgrade to format 3");
        drop(store3);

        let reader3 = Store::open_read_only(&format3_db).expect("open format 3 read-only");
        let missing = query_sql(
            &reader3,
            "SELECT rowid FROM item_search_terms(search_query('索引'))",
            TEST_BUDGET,
        )
        .expect_err("item_search_terms absent on format 3");
        let missing_msg = format!("{missing:#}");
        assert!(missing_msg.contains("Format 3"), "{missing_msg}");

        let fts_err = query_sql(
            &reader3,
            "SELECT rowid FROM item_search WHERE item_search MATCH '\"agent friendly\"'",
            TEST_BUDGET,
        )
        .expect_err("fts5 error on format 3");
        let fts_msg = format!("{fts_err:#}");
        assert!(fts_msg.contains("Format 3 index"), "{fts_msg}");
        assert!(
            fts_msg.contains("item_search(trigram_query('...'))"),
            "{fts_msg}"
        );
    }

    #[test]
    fn missing_column_and_table_errors_surface_inline_public_schema_hints() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");
        insert_search_fixture(&store);

        let bad_session_col = query_sql(&store, "SELECT cwd FROM sessions", TEST_BUDGET)
            .expect_err("sessions has working_directory, not cwd");
        let msg = format!("{bad_session_col:#}");
        assert!(msg.contains("sessions("), "{msg}");
        assert!(msg.contains("working_directory"), "{msg}");
        assert!(
            msg.contains("trace-index schema get <RELATION> --compact"),
            "{msg}"
        );

        let bad_join_col = query_sql(
            &store,
            "SELECT l.started_at, s.native_id FROM loops l JOIN sessions s ON s.session_id = l.session_id",
            TEST_BUDGET,
        )
        .expect_err("loops has start_record_id, not started_at");
        let join_msg = format!("{bad_join_col:#}");
        assert!(join_msg.contains("loops("), "{join_msg}");
        assert!(join_msg.contains("start_record_id"), "{join_msg}");
        assert!(join_msg.contains("sessions("), "{join_msg}");

        let bad_table = query_sql(&store, "SELECT * FROM ghost_table", TEST_BUDGET)
            .expect_err("ghost_table does not exist");
        let table_msg = format!("{bad_table:#}");
        assert!(
            table_msg.contains("available public relations:"),
            "{table_msg}"
        );
        assert!(table_msg.contains("sessions"), "{table_msg}");
        assert!(table_msg.contains("items"), "{table_msg}");
    }

    #[test]
    fn enforces_fts_access_audit_and_hints_on_tool_call_search() {
        let directory = tempdir().expect("temp directory");
        let database = directory.path().join("index.sqlite");
        let store = Store::open(&database).expect("open store");
        insert_search_fixture(&store);
        store
            .connection()
            .execute_batch(
                r#"
                INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, semantic)
                VALUES (
                    2, 1, 1, 1, 1,
                    '{"role":"agent.tool_call","value":{"tool_name":"read_file","arguments":{"path":"docs/SKILL.md","note":"智能体使用指南"}},"evidence_strength":"structural"}'
                );
                INSERT INTO item_records(item_id, record_id) VALUES (2, 1);
                INSERT INTO tool_call_search(rowid, input_text)
                VALUES (2, 'docs skill md 智能 能体 体使 使用 用指 指南');
                "#,
            )
            .expect("insert tool call search fixture");

        // Public schema exposes tool_call_search(input_text).
        let schema = public_schema(&store, &["tool_call_search"], true).expect("schema");
        assert_eq!(schema.objects.len(), 1);
        assert_eq!(schema.objects[0].name, "tool_call_search");
        assert_eq!(schema.objects[0].columns.len(), 1);
        assert_eq!(schema.objects[0].columns[0].name, "input_text");
        assert!(schema.objects[0].columns[0].nullable);

        // search_query() + CJK 3+ char phrase + non-zero bm25() all work.
        let report = query_sql(
            &store,
            "SELECT rowid, input_text, bm25(tool_call_search) AS score
               FROM tool_call_search(search_query('SKILL.md 智能体使用'))
              ORDER BY score",
            TEST_BUDGET,
        )
        .expect("query tool_call_search with search_query");
        assert_eq!(report.returned, 1);
        assert_eq!(report.rows[0]["rowid"], 2);
        assert!(report.rows[0]["input_text"].is_null());
        assert!(
            report.rows[0]["score"]
                .as_f64()
                .is_some_and(|score| score != 0.0),
            "expected non-zero bm25 score: {:?}",
            report.rows[0]["score"]
        );

        // MATCH form with search_query() also succeeds.
        let match_report = query_sql(
            &store,
            "SELECT rowid FROM tool_call_search WHERE tool_call_search MATCH search_query('SKILL.md')",
            TEST_BUDGET,
        )
        .expect("MATCH with search_query");
        assert_eq!(match_report.returned, 1);

        // Raw MATCH without search_query() is rejected by FtsAccessAudit.
        let raw_match = query_sql(
            &store,
            "SELECT rowid FROM tool_call_search WHERE tool_call_search MATCH 'skill'",
            TEST_BUDGET,
        )
        .expect_err("reject raw MATCH on tool_call_search");
        let raw_msg = format!("{raw_match:#}");
        assert!(
            raw_msg.contains("tool_call_search(search_query('...'))"),
            "{raw_msg}"
        );

        // FTS5 query error on tool_call_search points accurately to tool_call_search (not item_search).
        let fts_err = query_sql(
            &store,
            "SELECT rowid FROM tool_call_search WHERE tool_call_search MATCH search_query('skill') AND tool_call_search MATCH 'skill AND'",
            TEST_BUDGET,
        )
        .expect_err("fts5 syntax error on tool_call_search");
        let fts_msg = format!("{fts_err:#}");
        assert!(
            fts_msg.contains("tool_call_search(search_query('...'))"),
            "{fts_msg}"
        );
        assert!(!fts_msg.contains("item_search("), "{fts_msg}");

        // Format 5 read-only database opens cleanly and gives an in-place migration hint if queried.
        let format5_db = directory.path().join("format5.sqlite");
        let store5 = Store::open(&format5_db).expect("open format5");
        insert_search_fixture(&store5);
        store5
            .connection()
            .execute_batch(
                "DROP TRIGGER delete_tool_call_search_after_item_delete;
                 DROP TABLE tool_call_search;
                 PRAGMA user_version = 5;",
            )
            .expect("downgrade to format 5");
        drop(store5);

        let reader5 = Store::open_read_only(&format5_db).expect("open format 5 read-only");
        let missing_v5 = query_sql(
            &reader5,
            "SELECT rowid FROM tool_call_search(search_query('skill'))",
            TEST_BUDGET,
        )
        .expect_err("tool_call_search absent on format 5");
        let missing_v5_msg = format!("{missing_v5:#}");
        assert!(missing_v5_msg.contains("Format 5"), "{missing_v5_msg}");
        assert!(
            missing_v5_msg.contains("migrate in place"),
            "{missing_v5_msg}"
        );
    }
}
