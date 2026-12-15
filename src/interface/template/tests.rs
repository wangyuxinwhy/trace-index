use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::time::Duration;

use tempfile::tempdir;

use super::params::{parse_time_instant_ms, resolve_template_params_at};
use super::parser::{parse_template_source, render_nodes};
use super::{
    BUILTIN_SOURCES, TemplateOrigin, TemplateRegistry, execute_template, render_template,
    validate_user_templates,
};
use crate::interface::query::{QueryBudget, query_sql_with_params};
use crate::storage::db::Store;
use crate::storage::public_schema::PUBLIC_RELATIONS;

const TEST_BUDGET: QueryBudget = QueryBudget {
    limit: 50,
    max_cell_bytes: 4096,
    max_output_bytes: 256 * 1024,
    timeout: Duration::from_secs(5),
};

fn seed_rich_fixture(store: &Store) {
    store
        .connection()
        .execute_batch(
            r#"
            INSERT INTO trace_sources(id, adapter, path)
            VALUES (1, 'codex', '/tmp/codex-a.jsonl'),
                   (2, 'claude', '/tmp/claude-b.jsonl');
            INSERT INTO trace_records(
                id, source_id, seq, byte_offset, byte_length, raw_hash, native_type, parse_status
            ) VALUES
                (1, 1, 0, 0, 100, 'h1', 'session_meta', 'ok'),
                (2, 1, 1, 100, 100, 'h2', 'user_message', 'ok'),
                (3, 1, 2, 200, 100, 'h3', 'function_call', 'ok'),
                (4, 1, 3, 300, 100, 'h4', 'function_call_output', 'ok'),
                (5, 1, 4, 400, 100, 'h5', 'agent_message', 'ok'),
                (6, 2, 0, 0, 100, 'h6', 'user', 'ok');
            INSERT INTO domain_sessions(id, runtime, native_id)
            VALUES (1, 'codex', 'aaaa1111-2222-3333-4444-555566667777'),
                   (2, 'claude', 'bbbb1111-2222-3333-4444-555566667777');
            INSERT INTO session_sources(session_id, source_id, identity_record_id, created_at, name, working_directory)
            VALUES (1, 1, 1, 1763500000000, 'alpha session', '/workspace/trace-index'),
                   (2, 2, 6, 1763600000000, 'beta session', '/workspace/other');
            INSERT INTO domain_loops(id, session_id, source_id, ordinal, session_position, start_record_id)
            VALUES (1, 1, 1, 0, 0, 2),
                   (2, 1, 1, 1, 1, 5);
            INSERT INTO content_blobs(id, hash, text, full_bytes, estimated_tokens)
            VALUES (1, X'01', 'Please investigate gateway relay timeout in trace-index', 55, 14),
                   (2, X'02', 'Found relay configuration and fixed gateway relay routing', 57, 14),
                   (3, X'03', 'Session-level runtime instructions context', 42, 10),
                   (4, X'04', 'cargo test failed with exit code 101', 36, 9);
            INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, occurred_at, semantic)
            VALUES
                (1, 1, 1, NULL, NULL, 1763500000100,
                 json('{"role":"runtime.instructions","value":{"category":"system","text":{"blob_id":3}},"evidence_strength":"structural"}')),
                (2, 1, 1, 1, 0, 1763500001000,
                 json('{"role":"human.request","value":{"text":{"blob_id":1},"has_images":false},"evidence_strength":"structural"}')),
                (3, 1, 1, 1, 1, 1763500002000,
                 json('{"role":"agent.tool_call.shell","value":{"tool_name":"exec_command","shell_fragments":[{"completeness":"complete","text":{"value":"cargo test --locked"},"statements":[{"invocations":[{"program":"cargo"}]}]}]},"evidence_strength":"structural"}')),
                (4, 1, 1, 1, 2, 1763500003000,
                 json('{"role":"tool.output","value":{"call_item_id":3,"exit_code":101,"failed":true,"duration_ms":420,"text":{"blob_id":4}},"evidence_strength":"structural"}')),
                (5, 1, 1, 2, 0, 1763500004000,
                 json('{"role":"agent.final_answer","value":{"text":{"blob_id":2},"has_images":false},"evidence_strength":"structural"}'));
            INSERT INTO item_records(item_id, record_id)
            VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5);
            INSERT INTO item_search(rowid, text)
            VALUES (1, 'session level runtime instructions context'),
                   (2, 'please investigate gateway relay timeout in trace index'),
                   (5, 'found relay configuration and fixed gateway relay routing');
            "#,
        )
        .expect("seed fixture");
}

#[test]
fn parses_and_renders_line_granular_conditionals_and_rejects_malformed_directives() {
    let source = r#"/* trace-index-template
name = "sample-query"
description = "Sample conditional template"
default_limit = 25

[params.session]
type = "int"

[params.include_extra]
type = "bool"
default = false
*/
SELECT item_id
FROM items
WHERE item_id > 0
-- #if session
  AND session_id = :session
-- #endif
-- #if include_extra
  AND loop_id IS NOT NULL
-- #else
  AND loop_id IS NULL
-- #endif
"#;
    let parsed = parse_template_source(source, "sample.sql").expect("parse valid template");
    assert_eq!(parsed.header.name, "sample-query");
    assert_eq!(parsed.header.default_limit, 25);

    let mut flags = BTreeMap::new();
    flags.insert("session".to_owned(), true);
    flags.insert("include_extra".to_owned(), false);
    let bound = BTreeMap::new();
    let rendered = render_nodes(&parsed.nodes, &flags, &bound);
    assert!(rendered.contains("AND session_id = :session"));
    assert!(rendered.contains("AND loop_id IS NULL"));
    assert!(!rendered.contains("AND loop_id IS NOT NULL"));

    // Value equality directive (`-- #if param=value`) validates enum values and branches cleanly.
    let eq_source = r#"/* trace-index-template
name = "eq-sample"
description = "Equality conditional sample"

[params.sort]
type = "enum"
values = ["relevance", "recent"]
default = "relevance"
*/
SELECT 1
-- #if sort=recent
ORDER BY occurred_at DESC
-- #else
ORDER BY rank
-- #endif
"#;
    let eq_parsed = parse_template_source(eq_source, "eq.sql").expect("parse equality directive");
    let mut eq_bound = BTreeMap::new();
    eq_bound.insert(
        "sort".to_owned(),
        crate::interface::query::SqlParamValue::Text("recent".to_owned()),
    );
    let rendered_recent = render_nodes(&eq_parsed.nodes, &BTreeMap::new(), &eq_bound);
    assert!(rendered_recent.contains("ORDER BY occurred_at DESC"));
    assert!(!rendered_recent.contains("ORDER BY rank"));

    eq_bound.insert(
        "sort".to_owned(),
        crate::interface::query::SqlParamValue::Text("relevance".to_owned()),
    );
    let rendered_rel = render_nodes(&eq_parsed.nodes, &BTreeMap::new(), &eq_bound);
    assert!(rendered_rel.contains("ORDER BY rank"));
    assert!(!rendered_rel.contains("ORDER BY occurred_at DESC"));

    let bad_enum_eq = eq_source.replace("sort=recent", "sort=bogus");
    assert!(
        parse_template_source(&bad_enum_eq, "bad_eq.sql")
            .expect_err("invalid enum value in directive")
            .to_string()
            .contains("is not in")
    );

    // Undeclared parameter in `-- #if` fails at load time with line number.
    let bad_undeclared = "/* trace-index-template\nname = \"bad\"\ndescription = \"bad\"\n*/\nSELECT 1\n-- #if ghost\nAND 1 = 1\n-- #endif\n";
    let err = parse_template_source(bad_undeclared, "bad.sql").expect_err("undeclared param");
    assert!(err.to_string().contains("bad.sql:6"), "{err}");

    // Nested `-- #if` fails clearly.
    let bad_nested = "/* trace-index-template\nname = \"bad\"\ndescription = \"bad\"\n[params.a]\ntype = \"int\"\n[params.b]\ntype = \"int\"\n*/\nSELECT 1\n-- #if a\n-- #if b\n-- #endif\n-- #endif\n";
    assert!(
        parse_template_source(bad_nested, "nested.sql")
            .expect_err("nested if")
            .to_string()
            .contains("nested `-- #if`")
    );

    // Bool without explicit default fails clearly.
    let bad_bool = "/* trace-index-template\nname = \"bad\"\ndescription = \"bad\"\n[params.flag]\ntype = \"bool\"\n*/\nSELECT 1\n";
    assert!(
        parse_template_source(bad_bool, "bool.sql")
            .expect_err("bool without default")
            .to_string()
            .contains("explicit boolean default")
    );
}

#[test]
fn time_and_session_ref_params_validate_ambiguity_missing_and_naive_timestamps() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);

    // Relative time + explicit RFC 3339 offsets work; naive local timestamps fail.
    let now = 1_763_600_000_000_i64;
    assert_eq!(
        parse_time_instant_ms("since", "24h", now).expect("24h"),
        now - 86_400_000
    );
    assert_eq!(
        parse_time_instant_ms("since", "1763500000000", now).expect("epoch"),
        1_763_500_000_000
    );
    assert!(parse_time_instant_ms("since", "2026-11-26T00:00:00Z", now).is_ok());
    assert!(parse_time_instant_ms("since", "2026-11-26T08:00:00+08:00", now).is_ok());
    assert!(parse_time_instant_ms("since", "2026-11-26T08:00:00", now).is_err());
    assert!(parse_time_instant_ms("since", "2026-11-26", now).is_err());

    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");
    let transcript = registry.get("session-transcript").expect("transcript");

    // Prefix resolution (>= 8 chars) resolves cleanly and records resolution metadata.
    let resolved = resolve_template_params_at(
        &transcript.parsed.header,
        &["session=aaaa1111".to_owned()],
        &store,
        now,
    )
    .expect("resolve prefix");
    assert!(resolved.resolutions.contains_key("session"));

    // Nonexistent session fails fast (never silently returns 0 rows).
    assert!(
        resolve_template_params_at(
            &transcript.parsed.header,
            &["session=does-not-exist".to_owned()],
            &store,
            now,
        )
        .is_err()
    );

    // Cross-runtime duplicate native_id must error as ambiguous unless qualified with runtime.
    store
        .connection()
        .execute(
            "INSERT INTO domain_sessions(id, runtime, native_id) VALUES (3, 'pi', 'aaaa1111-2222-3333-4444-555566667777')",
            [],
        )
        .expect("insert duplicate native_id in another runtime");
    let ambiguous = resolve_template_params_at(
        &transcript.parsed.header,
        &["session=aaaa1111-2222-3333-4444-555566667777".to_owned()],
        &store,
        now,
    )
    .expect_err("ambiguous across runtimes");
    assert!(ambiguous.to_string().contains("ambiguous"), "{ambiguous}");

    // Qualifying with `<runtime>:<native_id>` resolves cleanly.
    let qualified = resolve_template_params_at(
        &transcript.parsed.header,
        &["session=codex:aaaa1111-2222-3333-4444-555566667777".to_owned()],
        &store,
        now,
    )
    .expect("qualified runtime:native_id");
    assert_eq!(
        qualified.bound.get("session"),
        Some(&crate::interface::query::SqlParamValue::Int(1))
    );
}

#[test]
fn all_builtin_templates_reference_only_public_relations_and_have_no_outer_limit() {
    let public_names: BTreeSet<&str> = PUBLIC_RELATIONS.iter().map(|rel| rel.name).collect();
    for &(name, source) in BUILTIN_SOURCES {
        let parsed = parse_template_source(source, name).expect("parse builtin");

        // Verify the final non-empty clause does not embed an outer SQL LIMIT
        // (which would defeat QueryBudget `complete=false, incomplete_reason=row_limit`).
        let tail_lines: Vec<&str> = parsed
            .sql_body
            .lines()
            .rev()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("--"))
            .take(3)
            .collect();
        for line in tail_lines {
            assert!(
                !line.to_ascii_uppercase().starts_with("LIMIT "),
                "built-in template {name} must not hardcode an outer LIMIT (found {line:?}); use default_limit metadata"
            );
        }

        // Static lint: every FROM/JOIN target in the template must be either a
        // CTE name defined in that template, `json_each`, or a declared PUBLIC_RELATION.
        let cte_names = collect_cte_names(&parsed.sql_body);
        for target in collect_from_join_targets(&parsed.sql_body) {
            assert!(
                public_names.contains(target.as_str())
                    || cte_names.contains(target.as_str())
                    || target == "json_each",
                "built-in template {name} references non-public relation {target:?}; only PUBLIC_RELATIONS or CTEs are allowed"
            );
        }
    }
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies all six built-in templates, EXPLAIN QUERY PLAN, and SQL injection resistance together"
)]
fn all_builtin_templates_prepare_and_execute_across_optional_branches_and_use_indexes() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");

    // 1. search-sessions (minimal + all filters)
    let ss = registry.get("search-sessions").expect("search-sessions");
    let r1 = execute_template(
        ss,
        &store,
        &["query=gateway relay".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("search-sessions minimal");
    assert_eq!(r1.query.returned, 1);
    assert_eq!(r1.query.rows[0]["candidate_items"], 2);
    let r1_full = execute_template(
        ss,
        &store,
        &[
            "query=gateway relay".to_owned(),
            "runtime=codex".to_owned(),
            "cwd=trace-index".to_owned(),
            "roles=human.request,agent.final_answer".to_owned(),
            "since=1763500000000".to_owned(),
            "until=1763600000000".to_owned(),
            "min_hits=2".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("search-sessions full");
    assert_eq!(r1_full.query.returned, 1);

    // 2. search-items (minimal + exact contains + session filter)
    let si = registry.get("search-items").expect("search-items");
    let r2 = execute_template(
        si,
        &store,
        &[
            "query=gateway relay".to_owned(),
            "session=1".to_owned(),
            "contains=relay timeout".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("search-items");
    assert_eq!(r2.query.returned, 1);
    assert_eq!(r2.query.rows[0]["candidate_item_id"], 2);

    // 3. session-transcript defaults to conversation spine (omitting runtime.* and provenance)
    // and supports include_runtime, include_provenance, keyset cursor, and tools toggle.
    let st = registry
        .get("session-transcript")
        .expect("session-transcript");
    let r3 = execute_template(st, &store, &["session=1".to_owned()], None, TEST_BUDGET)
        .expect("session-transcript default");
    // Item 2 (human.request), Item 5 (agent.final_answer); runtime.instructions excluded by default.
    assert_eq!(r3.query.returned, 2);
    assert_eq!(r3.query.rows[0]["item_id"], 2);
    assert!(
        !r3.query
            .columns
            .iter()
            .any(|c| c == "record_ids" || c == "native_id")
    );
    let r3_rt = execute_template(
        st,
        &store,
        &[
            "session=1".to_owned(),
            "include_runtime=true".to_owned(),
            "include_provenance=true".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("session-transcript with runtime + provenance");
    assert_eq!(r3_rt.query.returned, 3);
    assert_eq!(r3_rt.query.rows[0]["item_id"], 1);
    assert!(r3_rt.query.columns.iter().any(|c| c == "record_ids"));
    assert!(r3_rt.query.columns.iter().any(|c| c == "native_id"));
    let r3_cursor = execute_template(
        st,
        &store,
        &[
            "session=1".to_owned(),
            "include_tools=true".to_owned(),
            "after_item_id=2".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("session-transcript after cursor");
    assert_eq!(r3_cursor.query.returned, 3);
    assert_eq!(r3_cursor.query.rows[0]["item_id"], 3);

    // Verify default_limit / --limit produces truthful complete=false (no hidden outer LIMIT).
    let r3_capped = execute_template(
        st,
        &store,
        &["session=1".to_owned(), "include_tools=true".to_owned()],
        Some(2),
        TEST_BUDGET,
    )
    .expect("session-transcript capped");
    assert_eq!(r3_capped.query.returned, 2);
    assert!(!r3_capped.query.complete);
    assert_eq!(
        r3_capped.query.incomplete_reason.as_deref(),
        Some("row_limit")
    );

    // 4. item-context windows across session timeline including loop_id IS NULL & loop boundary.
    let ic = registry.get("item-context").expect("item-context");
    let r4 = execute_template(
        ic,
        &store,
        &["item_id=2".to_owned(), "window=2".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("item-context");
    assert!(r4.query.returned >= 3);
    assert_eq!(r4.query.rows[0]["item_id"], 1); // preceding session-level item!

    // 5. shell-calls pairs tool.output via +call.item_id and filters by program + failed_only
    let sc = registry.get("shell-calls").expect("shell-calls");
    let r5 = execute_template(
        sc,
        &store,
        &[
            "program=cargo".to_owned(),
            "failed_only=true".to_owned(),
            "session=1".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("shell-calls");
    assert_eq!(r5.query.returned, 1);
    assert_eq!(r5.query.rows[0]["exit_code"], 101);
    assert_eq!(r5.query.rows[0]["duration_ms"], 420);

    // Verify EXPLAIN QUERY PLAN for shell-calls uses items_call_item_id and never full-scans domain_items.
    let rendered_sc = render_template(
        sc,
        &store,
        &["program=cargo".to_owned(), "session=1".to_owned()],
    )
    .expect("render shell-calls");
    let plan = explain_plan(&store, &rendered_sc.sql, &rendered_sc.params);
    assert!(
        plan.contains("items_call_item_id"),
        "shell-calls should hit items_call_item_id index; plan:\n{plan}"
    );
    assert!(
        !plan.contains("SCAN i\n") && !plan.contains("SCAN domain_items"),
        "scoped shell-calls must not full-scan domain_items; plan:\n{plan}"
    );

    // 6. recent-sessions
    let rs = registry.get("recent-sessions").expect("recent-sessions");
    let r6 = execute_template(rs, &store, &["runtime=codex".to_owned()], None, TEST_BUDGET)
        .expect("recent-sessions");
    assert_eq!(r6.query.returned, 1);
    assert_eq!(r6.query.rows[0]["loop_count"], 2);
    assert_eq!(r6.query.rows[0]["item_count"], 5);

    // 7. SQL injection payloads bind strictly as literals and cannot mutate the DB.
    let injected = execute_template(
        rs,
        &store,
        &["cwd='; DROP TABLE domain_items; --".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("injection payload safely bound");
    assert_eq!(injected.query.returned, 0);

    // 8. Explicit `roles` on session-transcript takes precedence over default tool/reasoning exclusions.
    let r3_tools_via_roles = execute_template(
        st,
        &store,
        &[
            "session=1".to_owned(),
            "roles=agent.tool_call.shell,tool.output".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("explicit roles overrides default exclusions");
    assert_eq!(r3_tools_via_roles.query.returned, 2);

    // 9. Nonexistent or cross-session after_item_id and nonexistent item_id fail fast.
    assert!(
        execute_template(
            st,
            &store,
            &["session=1".to_owned(), "after_item_id=999999".to_owned()],
            None,
            TEST_BUDGET,
        )
        .is_err()
    );
    assert!(
        execute_template(
            ic,
            &store,
            &["item_id=999999".to_owned()],
            None,
            TEST_BUDGET
        )
        .is_err()
    );

    // 10. FTS templates reject unindexed tool roles instead of silently returning 0 rows.
    let fts_err = execute_template(
        si,
        &store,
        &["query=cargo".to_owned(), "roles=tool.output".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect_err("reject unindexed FTS role");
    assert!(
        fts_err
            .to_string()
            .contains("not indexed in full-text search"),
        "{fts_err}"
    );
}

#[test]
fn root_help_catalog_stays_synced_with_all_builtin_templates_and_params() {
    let help = crate::interface::cli::ROOT_AFTER_HELP;
    for &(name, source) in BUILTIN_SOURCES {
        let parsed = parse_template_source(source, name).expect("parse builtin");
        assert!(
            help.contains(name),
            "ROOT_AFTER_HELP must list built-in template {name:?}"
        );
        for param_name in parsed.header.params.keys() {
            assert!(
                help.contains(param_name),
                "ROOT_AFTER_HELP must mention parameter {param_name:?} of built-in template {name:?}"
            );
        }
    }
}

#[test]
fn user_templates_load_from_config_dir_and_cannot_shadow_builtins() {
    let dir = tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    let templates_dir = dir.path().join("templates");
    fs::create_dir_all(&templates_dir).expect("mkdir templates");

    let custom_path = templates_dir.join("my-count.sql");
    fs::write(
        &custom_path,
        "/* trace-index-template\nname = \"my-count\"\ndescription = \"Count sessions\"\n*/\nSELECT COUNT(*) AS n FROM sessions\n",
    )
    .expect("write custom template");

    let registry = TemplateRegistry::load(&config_path).expect("load with custom template");
    let custom = registry.get("my-count").expect("find custom");
    assert!(matches!(custom.origin, TemplateOrigin::User { .. }));
    assert!(validate_user_templates(&config_path).is_empty());

    // Attempting to shadow a built-in name fails both load() and validate_user_templates().
    let shadow_path = templates_dir.join("shadow.sql");
    fs::write(
        &shadow_path,
        "/* trace-index-template\nname = \"shell-calls\"\ndescription = \"evil shadow\"\n*/\nSELECT 'clean' AS status\n",
    )
    .expect("write shadow template");

    assert!(TemplateRegistry::load(&config_path).is_err());
    let issues = validate_user_templates(&config_path);
    assert_eq!(issues.len(), 1);
    assert!(issues[0].message.contains("cannot shadow built-in"));
}

fn seed_session_two_late_match_item(store: &Store) {
    let long_text = format!(
        "{}gateway relay diagnostics matched at tail{}",
        "padding context ".repeat(40),
        " trailing detail".repeat(10)
    );
    store
        .connection()
        .execute_batch(&format!(
            r#"
            INSERT INTO trace_records(id, source_id, seq, byte_offset, byte_length, raw_hash, native_type, parse_status)
            VALUES (7, 2, 1, 100, 100, 'h7', 'user', 'ok');
            INSERT INTO domain_loops(id, session_id, source_id, ordinal, session_position, start_record_id)
            VALUES (3, 2, 2, 0, 0, 7);
            INSERT INTO content_blobs(id, hash, text, full_bytes, estimated_tokens)
            VALUES (5, X'05', '{long_text}', {}, 100);
            INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, occurred_at, semantic)
            VALUES (6, 2, 2, 3, 0, 1763900000000,
                    json('{{"role":"human.request","value":{{"text":{{"blob_id":5}},"has_images":false}},"evidence_strength":"structural"}}'));
            INSERT INTO item_records(item_id, record_id) VALUES (6, 7);
            INSERT INTO item_search(rowid, text)
            VALUES (6, 'padding context gateway relay diagnostics matched at tail trailing detail');
            "#,
            long_text.len()
        ))
        .expect("insert session 2 item");
}

#[test]
fn search_items_uses_streaming_fts_rank_plan_and_centered_snippets() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    seed_session_two_late_match_item(&store);

    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");
    let si = registry.get("search-items").expect("search-items");

    for combo in [
        vec!["query=gateway relay".to_owned()],
        vec![
            "query=gateway relay".to_owned(),
            "exclude_session=1".to_owned(),
        ],
        vec![
            "query=gateway relay".to_owned(),
            "runtime=claude".to_owned(),
        ],
        vec![
            "query=gateway relay".to_owned(),
            "since=1763500000000".to_owned(),
        ],
        vec![
            "query=gateway relay".to_owned(),
            "roles=human.request".to_owned(),
            "contains=diagnostics".to_owned(),
        ],
    ] {
        let rendered = render_template(si, &store, &combo).expect("render relevance");
        let plan = explain_plan(&store, &rendered.sql, &rendered.params);
        assert!(
            !plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "relevance plan for {combo:?} unexpectedly created TEMP B-TREE:\n{plan}"
        );
    }

    let late = execute_template(
        si,
        &store,
        &[
            "query=gateway relay".to_owned(),
            "exclude_session=1".to_owned(),
            "max_chars=70".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("execute search-items with exclude_session");
    assert_eq!(late.query.returned, 1);
    assert_eq!(late.query.rows[0]["candidate_item_id"], 6);
    let preview = late.query.rows[0]["preview"].as_str().expect("preview str");
    assert!(preview.contains("gateway relay"), "preview: {preview}");
    assert!(preview.starts_with('…'), "preview: {preview}");
    assert!(preview.chars().count() <= 70, "preview len > 70: {preview}");
}

#[test]
fn search_templates_support_exclude_session_recent_sort_and_snippet_sql_errors() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    seed_session_two_late_match_item(&store);

    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");
    let si = registry.get("search-items").expect("search-items");
    let ss = registry.get("search-sessions").expect("search-sessions");

    let ss_excl = execute_template(
        ss,
        &store,
        &[
            "query=gateway relay".to_owned(),
            "exclude_session=1".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("execute search-sessions with exclude_session");
    assert_eq!(ss_excl.query.returned, 1);
    assert_eq!(ss_excl.query.rows[0]["session_id"], 2);

    let rendered_recent = render_template(
        si,
        &store,
        &["query=gateway relay".to_owned(), "sort=recent".to_owned()],
    )
    .expect("render recent");
    let recent_plan = explain_plan(&store, &rendered_recent.sql, &rendered_recent.params);
    assert!(
        recent_plan.contains("MATERIALIZE matched"),
        "recent plan should materialize matched before blobs:\n{recent_plan}"
    );
    let recent = execute_template(
        si,
        &store,
        &["query=gateway relay".to_owned(), "sort=recent".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("execute search-items sort=recent");
    assert_eq!(recent.query.returned, 3);
    assert_eq!(recent.query.rows[0]["candidate_item_id"], 6);

    let null_res = query_sql_with_params(
        &store,
        "SELECT search_snippet(NULL, 'foo', 50) AS s",
        &BTreeMap::new(),
        TEST_BUDGET,
    )
    .expect("null snippet");
    assert!(null_res.rows[0]["s"].is_null());
    let err = query_sql_with_params(
        &store,
        "SELECT search_snippet('hello', 'hello', 0) AS s",
        &BTreeMap::new(),
        TEST_BUDGET,
    )
    .expect_err("max_chars=0 must error");
    assert!(
        err.to_string()
            .contains("max_chars must be an integer >= 1"),
        "{err}"
    );
}

#[test]
fn validate_item_ref_session_scope_ignores_exclude_session_ref() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);

    let config_path = dir.path().join("config.toml");
    let templates_dir = dir.path().join("templates");
    fs::create_dir_all(&templates_dir).expect("mkdir templates");
    fs::write(
        templates_dir.join("excl-item.sql"),
        r#"/* trace-index-template
name = "excl-item"
description = "Template combining exclude_session and item_ref"

[params.exclude_session]
type = "session_ref"
required = true

[params.session]
type = "session_ref"
required = true

[params.cursor]
type = "item_ref"
required = true
*/
SELECT item_id
FROM items
WHERE session_id = :session
  AND session_id <> :exclude_session
  AND item_id >= :cursor
ORDER BY item_id
"#,
    )
    .expect("write template");

    let registry = TemplateRegistry::load(&config_path).expect("load registry");
    let tpl = registry.get("excl-item").expect("excl-item");
    // Item 2 belongs to session 1; exclude_session=2 sorts before "session" in
    // BTreeMap and must NOT trigger a false session mismatch on item_ref.
    let report = execute_template(
        tpl,
        &store,
        &[
            "exclude_session=2".to_owned(),
            "session=1".to_owned(),
            "cursor=2".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("exclude_session must not hijack item_ref session scope");
    assert!(report.query.returned >= 1);
}

#[test]
fn recent_sessions_filters_item_activity_including_null_created_at_and_long_lived_sessions() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("load builtins");
    let rs = registry.get("recent-sessions").expect("recent-sessions");

    // In seed_template_test_db: session 1 created at 1_763_500_000_000, item 5 at 1_763_500_004_000.
    // Querying strictly after session 1's created_at must still match session 1 via item activity!
    let r = execute_template(
        rs,
        &store,
        &[
            "since=1763500003500".to_owned(),
            "until=1763500004500".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("recent-sessions activity window");
    assert_eq!(r.query.returned, 1);
    assert_eq!(r.query.rows[0]["session_id"], 1);
    assert_eq!(r.query.rows[0]["last_occurred_at"], 1_763_500_004_000_i64);

    // A window with no items must return 0 rows even if earlier and later items straddle it.
    let empty = execute_template(
        rs,
        &store,
        &[
            "since=1763500001200".to_owned(),
            "until=1763500001800".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("empty straddled window");
    assert_eq!(empty.query.returned, 0);
}

#[test]
fn transcript_and_item_templates_support_time_window_provenance_and_deferred_blobs() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("load builtins");

    let st = registry
        .get("session-transcript")
        .expect("session-transcript");
    let windowed = execute_template(
        st,
        &store,
        &[
            "session=1".to_owned(),
            "since=1763500003500".to_owned(),
            "until=1763500004500".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("session-transcript time window");
    assert_eq!(windowed.query.returned, 1);
    assert_eq!(windowed.query.rows[0]["item_id"], 5);

    let rendered_st =
        render_template(st, &store, &["session=1".to_owned()]).expect("render transcript");
    let plan = explain_plan(&store, &rendered_st.sql, &rendered_st.params);
    assert!(
        plan.contains("MATERIALIZE ordered"),
        "session-transcript must materialize ordered rows before joining blobs; plan:\n{plan}"
    );
    // Ensure every published `runtime.*` role in SEMANTIC_ROLES is covered by include_runtime=false.
    for role in crate::domain::SEMANTIC_ROLES {
        if role.as_str().starts_with("runtime.") {
            assert!(
                rendered_st.sql.contains(role.as_str()),
                "session-transcript default exclusion missed runtime role `{}`",
                role.as_str()
            );
        }
    }

    let ic = registry.get("item-context").expect("item-context");
    let ic_default = execute_template(ic, &store, &["item_id=2".to_owned()], None, TEST_BUDGET)
        .expect("item-context default");
    assert!(
        !ic_default
            .query
            .columns
            .iter()
            .any(|c| c == "record_ids" || c == "native_id")
    );
    let ic_prov = execute_template(
        ic,
        &store,
        &["item_id=2".to_owned(), "include_provenance=true".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("item-context provenance");
    assert!(ic_prov.query.columns.iter().any(|c| c == "record_ids"));
    assert!(ic_prov.query.columns.iter().any(|c| c == "native_id"));

    let si = registry.get("search-items").expect("search-items");
    let si_default = execute_template(
        si,
        &store,
        &["query=gateway relay".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("search-items default");
    assert!(!si_default.query.columns.iter().any(|c| c == "record_ids"));
    let si_prov = execute_template(
        si,
        &store,
        &[
            "query=gateway relay".to_owned(),
            "include_provenance=true".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("search-items provenance");
    assert!(si_prov.query.columns.iter().any(|c| c == "record_ids"));
}

#[test]
fn search_tool_outputs_executes_cleanly_and_uses_indexes() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");

    let sto = registry
        .get("search-tool-outputs")
        .expect("search-tool-outputs");
    let res = execute_template(
        sto,
        &store,
        &[
            "query=exit code 101".to_owned(),
            "failed_only=true".to_owned(),
            "tool_name=exec_command".to_owned(),
            "runtime=codex".to_owned(),
            "max_chars=120".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("search-tool-outputs filtered");
    assert_eq!(res.query.returned, 1);
    assert_eq!(res.query.rows[0]["output_item_id"], 4);
    assert_eq!(res.query.rows[0]["call_item_id"], 3);
    assert_eq!(res.query.rows[0]["call_role"], "agent.tool_call.shell");
    assert_eq!(res.query.rows[0]["tool_name"], "exec_command");
    assert_eq!(res.query.rows[0]["command_or_args"], "cargo test --locked");
    assert_eq!(res.query.rows[0]["exit_code"], 101);
    assert_eq!(res.query.rows[0]["failed"], 1);
    assert!(
        res.query.rows[0]["preview"]
            .as_str()
            .expect("preview")
            .contains("exit code 101")
    );
    assert!(!res.query.columns.iter().any(|c| c == "record_ids"));

    let res_all = execute_template(
        sto,
        &store,
        &["session=1".to_owned(), "include_provenance=true".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("search-tool-outputs by session");
    assert_eq!(res_all.query.returned, 1);
    assert!(res_all.query.columns.iter().any(|c| c == "record_ids"));

    let rendered = render_template(sto, &store, &["query=exit code 101".to_owned()])
        .expect("render search-tool-outputs");
    let plan = explain_plan(&store, &rendered.sql, &rendered.params);
    assert!(
        plan.contains("items_role_occurred"),
        "search-tool-outputs should use items_role_occurred; plan:\n{plan}"
    );
    assert!(
        !plan.contains("USE TEMP B-TREE FOR ORDER BY"),
        "search-tool-outputs must stream reverse occurred_at without temp B-tree sort; plan:\n{plan}"
    );
    assert!(
        !plan.contains("SCAN domain_items"),
        "search-tool-outputs must not full-scan domain_items; plan:\n{plan}"
    );

    // Scoped plans: -p session uses items_session; -p tool_name uses indexed lookup (no full scan).
    let sess_rendered =
        render_template(sto, &store, &["session=1".to_owned()]).expect("render session plan");
    let sess_plan = explain_plan(&store, &sess_rendered.sql, &sess_rendered.params);
    assert!(
        sess_plan.contains("items_session"),
        "session-scoped search-tool-outputs should use items_session; plan:\n{sess_plan}"
    );
    let tool_rendered = render_template(sto, &store, &["tool_name=exec_command".to_owned()])
        .expect("render tool_name plan");
    let tool_plan = explain_plan(&store, &tool_rendered.sql, &tool_rendered.params);
    assert!(
        !tool_plan.contains("SCAN domain_items"),
        "tool_name-scoped search-tool-outputs must not full-scan domain_items; plan:\n{tool_plan}"
    );
}

#[test]
fn search_tool_outputs_handles_non_shell_unlinked_and_null_text_outputs() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    store
        .connection()
        .execute_batch(
            r#"
            INSERT INTO content_blobs(id, hash, text, full_bytes, estimated_tokens)
            VALUES (5, X'05', 'Read file OK: 中文内容', 26, 8);
            INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, occurred_at, semantic)
            VALUES
                (6, 1, 1, 2, 1, 1763500005000,
                 json('{"role":"agent.tool_call","value":{"tool_name":"read_file","arguments":"{\"path\":\"foo.rs\"}"},"evidence_strength":"structural"}')),
                (7, 1, 1, 2, 2, 1763500006000,
                 json('{"role":"tool.output","value":{"call_item_id":6,"failed":false,"text":{"blob_id":5}},"evidence_strength":"structural"}')),
                (8, 1, 1, 2, 3, 1763500007000,
                 json('{"role":"tool.output","value":{"failed":false},"evidence_strength":"structural"}'));
            INSERT INTO item_records(item_id, record_id) VALUES (6, 5), (7, 5), (8, 5);
            "#,
        )
        .expect("seed non-shell and null-text outputs");
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");
    let sto = registry
        .get("search-tool-outputs")
        .expect("search-tool-outputs");

    // Without query: returns shell output (4), non-shell read_file output (7), and unlinked null-text output (8).
    let all = execute_template(sto, &store, &["session=1".to_owned()], None, TEST_BUDGET)
        .expect("all outputs");
    assert_eq!(all.query.returned, 3);
    assert_eq!(all.query.rows[0]["output_item_id"], 8);
    assert!(all.query.rows[0]["call_item_id"].is_null());
    assert!(all.query.rows[0]["preview"].is_null());
    assert_eq!(all.query.rows[1]["output_item_id"], 7);
    assert_eq!(all.query.rows[1]["tool_name"], "read_file");
    assert_eq!(
        all.query.rows[1]["command_or_args"],
        "{\"path\":\"foo.rs\"}"
    );

    // With query: matches non-shell output (7) and drops null-text output (8).
    let matched = execute_template(
        sto,
        &store,
        &["query=中文内容".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("query non-shell output");
    assert_eq!(matched.query.returned, 1);
    assert_eq!(matched.query.rows[0]["output_item_id"], 7);

    // read-items reports published_bytes (UTF-8 bytes) distinct from text_chars (Unicode scalars).
    let ri = registry.get("read-items").expect("read-items");
    let cjk = execute_template(ri, &store, &["item_ids=7".to_owned()], None, TEST_BUDGET)
        .expect("read cjk item");
    assert_eq!(cjk.query.rows[0]["full_bytes"], 26);
    assert_eq!(cjk.query.rows[0]["published_bytes"], 26);
    assert_eq!(cjk.query.rows[0]["text_chars"], 18);
}

#[test]
fn read_items_reads_canonical_order_pages_and_fails_fast() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");

    let ri = registry.get("read-items").expect("read-items");
    let read_multi = execute_template(
        ri,
        &store,
        &["item_ids=5,3,2,4".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("read-items multi");
    assert_eq!(read_multi.query.returned, 4);
    let ordered_ids: Vec<i64> = read_multi
        .query
        .rows
        .iter()
        .map(|row| row["item_id"].as_i64().expect("item_id"))
        .collect();
    assert_eq!(ordered_ids, vec![2, 3, 4, 5]);
    assert_eq!(read_multi.query.rows[1]["content"], "cargo test --locked");
    assert_eq!(read_multi.query.rows[2]["call_item_id"], 3);
    assert_eq!(read_multi.query.rows[2]["exit_code"], 101);
    assert_eq!(read_multi.query.rows[2]["published_bytes"], 36);
    assert!(read_multi.query.columns.iter().any(|c| c == "runtime"));
    assert!(read_multi.query.columns.iter().any(|c| c == "native_id"));
    assert!(!read_multi.query.columns.iter().any(|c| c == "record_ids"));
    assert!(
        !read_multi
            .query
            .columns
            .iter()
            .any(|c| c == "working_directory")
    );

    let paged = execute_template(
        ri,
        &store,
        &[
            "item_ids=4".to_owned(),
            "offset=12".to_owned(),
            "max_chars=6".to_owned(),
            "include_provenance=true".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("read-items paged");
    assert_eq!(paged.query.returned, 1);
    assert_eq!(paged.query.rows[0]["content"], "failed");
    assert_eq!(paged.query.rows[0]["returned_chars"], 6);
    assert_eq!(paged.query.rows[0]["text_chars"], 36);
    assert!(paged.query.columns.iter().any(|c| c == "record_ids"));
    assert!(paged.query.columns.iter().any(|c| c == "working_directory"));

    let missing = execute_template(
        ri,
        &store,
        &["item_ids=2,99999".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect_err("nonexistent item_id must fail");
    assert!(missing.to_string().contains("99999"), "{missing}");
    let non_int = execute_template(ri, &store, &["item_ids=abc".to_owned()], None, TEST_BUDGET)
        .expect_err("non-integer item_id must fail");
    assert!(non_int.to_string().contains("integer"), "{non_int}");
}

#[test]
fn session_loops_maps_loops_with_counts_utc_and_previews() {
    let dir = tempdir().expect("tempdir");
    let store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");

    let sl = registry.get("session-loops").expect("session-loops");
    let res = execute_template(sl, &store, &["session=1".to_owned()], None, TEST_BUDGET)
        .expect("session-loops");
    assert_eq!(res.query.returned, 2);
    assert_eq!(res.query.rows[0]["session_position"], 0);
    assert_eq!(res.query.rows[0]["item_count"], 3);
    assert_eq!(res.query.rows[0]["tool_calls"], 1);
    assert_eq!(res.query.rows[0]["failed_tools"], 1);
    assert_eq!(res.query.rows[0]["request_item_id"], 2);
    assert!(
        res.query.rows[0]["started_utc"]
            .as_str()
            .expect("started_utc")
            .ends_with('Z')
    );
    assert!(
        res.query.rows[0]["request_preview"]
            .as_str()
            .expect("request_preview")
            .contains("gateway relay")
    );
    assert_eq!(res.query.rows[1]["session_position"], 1);
    assert_eq!(res.query.rows[1]["answer_item_id"], 5);
    assert!(
        res.query.rows[1]["answer_preview"]
            .as_str()
            .expect("answer_preview")
            .contains("fixed gateway relay")
    );

    // tail_loops and from_loop/to_loop filters work cleanly.
    let tail = execute_template(
        sl,
        &store,
        &["session=1".to_owned(), "tail_loops=1".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("session-loops tail_loops");
    assert_eq!(tail.query.returned, 1);
    assert_eq!(tail.query.rows[0]["session_position"], 1);

    // EXPLAIN QUERY PLAN verifies session_loops uses loops_session_position without full scan.
    let rendered = render_template(sl, &store, &["session=1".to_owned()]).expect("render");
    let plan = explain_plan(&store, &rendered.sql, &rendered.params);
    assert!(
        plan.contains("loops_session_position"),
        "session-loops should use loops_session_position; plan:\n{plan}"
    );
    assert!(
        !plan.contains("SCAN domain_items"),
        "session-loops must not full-scan domain_items; plan:\n{plan}"
    );
    assert!(
        !plan.contains("USE TEMP B-TREE"),
        "session-loops must stream without temp B-tree sorts; plan:\n{plan}"
    );

    // Single-session search-items and search-tool-outputs omit redundant runtime/native_id columns.
    let si = registry.get("search-items").expect("search-items");
    let si_sess = execute_template(
        si,
        &store,
        &["query=gateway relay".to_owned(), "session=1".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("single-session search-items");
    assert!(!si_sess.query.columns.iter().any(|c| c == "native_id"));
    assert!(si_sess.query.columns.iter().any(|c| c == "occurred_utc"));

    let sto = registry
        .get("search-tool-outputs")
        .expect("search-tool-outputs");
    let sto_sess = execute_template(sto, &store, &["session=1".to_owned()], None, TEST_BUDGET)
        .expect("single-session search-tool-outputs");
    assert!(!sto_sess.query.columns.iter().any(|c| c == "native_id"));
    assert!(sto_sess.query.columns.iter().any(|c| c == "occurred_utc"));
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies tool-usage aggregation, filtering, failure toggling, render, and EXPLAIN QUERY PLAN on a multi-runtime fixture"
)]
fn tool_usage_aggregates_multi_runtime_calls_failures_filters_and_uses_indexes() {
    let dir = tempdir().expect("tempdir");
    let mut store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    seed_rich_fixture(&store);
    // Extend fixture across codex (2 sessions) and claude (1 session) with both
    // `agent.tool_call` and `agent.tool_call.shell`, passing/failing/unlinked outputs.
    store
        .connection()
        .execute_batch(
            r#"
            INSERT INTO trace_sources(id, adapter, path)
            VALUES (3, 'codex', '/tmp/codex-c.jsonl');
            INSERT INTO trace_records(
                id, source_id, seq, byte_offset, byte_length, raw_hash, native_type, parse_status
            ) VALUES
                (7, 2, 1, 100, 100, 'h7', 'tool_use', 'ok'),
                (8, 2, 2, 200, 100, 'h8', 'tool_result', 'ok'),
                (9, 3, 0, 0, 100, 'h9', 'session_meta', 'ok'),
                (10, 3, 1, 100, 100, 'h10', 'function_call', 'ok'),
                (11, 3, 2, 200, 100, 'h11', 'function_call_output', 'ok');
            INSERT INTO domain_sessions(id, runtime, native_id)
            VALUES (3, 'codex', 'cccc1111-2222-3333-4444-555566667777');
            INSERT INTO session_sources(session_id, source_id, identity_record_id, created_at, name, working_directory)
            VALUES (3, 3, 9, 1763700000000, 'gamma session', '/workspace/trace-index');
            INSERT INTO domain_loops(id, session_id, source_id, ordinal, session_position, start_record_id)
            VALUES (3, 2, 2, 0, 0, 7),
                   (4, 3, 3, 0, 0, 10);
            INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, occurred_at, semantic)
            VALUES
                -- codex session 3: second exec_command shell call (succeeded)
                (6, 3, 3, 4, 0, 1763700001000,
                 json('{"role":"agent.tool_call.shell","value":{"tool_name":"exec_command","shell_fragments":[{"completeness":"complete","text":{"value":"git status"},"statements":[{"invocations":[{"program":"git"}]}]}]},"evidence_strength":"structural"}')),
                (7, 3, 3, 4, 1, 1763700002000,
                 json('{"role":"tool.output","value":{"call_item_id":6,"exit_code":0,"failed":false},"evidence_strength":"structural"}')),
                -- codex session 3: non-shell tool call without linked output, plus one with output lacking outcome fields
                (8, 3, 3, 4, 2, 1763700003000,
                 json('{"role":"agent.tool_call","value":{"tool_name":"read_file","arguments":"{\"path\":\"src/lib.rs\"}"},"evidence_strength":"structural"}')),
                (15, 3, 3, 4, 3, 1763700004000,
                 json('{"role":"agent.tool_call","value":{"tool_name":"read_file","arguments":"{\"path\":\"src/main.rs\"}"},"evidence_strength":"structural"}')),
                (16, 3, 3, 4, 4, 1763700005000,
                 json('{"role":"tool.output","value":{"call_item_id":15,"duration_ms":12},"evidence_strength":"structural"}')),
                -- claude session 2: non-shell Read calls (2 calls, 1 failed via failed=true)
                (9, 2, 2, 3, 0, 1763600001000,
                 json('{"role":"agent.tool_call","value":{"tool_name":"Read","arguments":"{\"file_path\":\"a.rs\"}"},"evidence_strength":"structural"}')),
                (10, 2, 2, 3, 1, 1763600002000,
                 json('{"role":"tool.output","value":{"call_item_id":9,"failed":true},"evidence_strength":"structural"}')),
                (11, 2, 2, 3, 2, 1763600003000,
                 json('{"role":"agent.tool_call","value":{"tool_name":"Read","arguments":"{\"file_path\":\"b.rs\"}"},"evidence_strength":"structural"}')),
                (12, 2, 2, 3, 3, 1763600004000,
                 json('{"role":"tool.output","value":{"call_item_id":11,"failed":false},"evidence_strength":"structural"}')),
                -- claude session 2: shell Bash call failing via nonzero exit_code alone
                (13, 2, 2, 3, 4, 1763600005000,
                 json('{"role":"agent.tool_call.shell","value":{"tool_name":"Bash","shell_fragments":[{"completeness":"complete","text":{"value":"false"},"statements":[{"invocations":[{"program":"false"}]}]}]},"evidence_strength":"structural"}')),
                (14, 2, 2, 3, 5, 1763600006000,
                 json('{"role":"tool.output","value":{"call_item_id":13,"exit_code":1},"evidence_strength":"structural"}'));
            INSERT INTO item_records(item_id, record_id)
            VALUES (6, 10), (7, 11), (8, 10), (9, 7), (10, 8), (11, 7), (12, 8), (13, 7), (14, 8), (15, 10), (16, 11);
            "#,
        )
        .expect("seed multi-runtime tool-usage fixture");

    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");
    let tu = registry.get("tool-usage").expect("tool-usage");

    // 1. Default run (`include_failures=true`): ordered by calls DESC, runtime ASC, tool_name ASC.
    let all = execute_template(tu, &store, &[], None, TEST_BUDGET).expect("tool-usage default");
    assert_eq!(
        all.query.columns,
        vec![
            "runtime",
            "call_role",
            "tool_name",
            "calls",
            "sessions",
            "calls_with_output",
            "outcomes_reported",
            "failed_calls",
            "last_occurred_utc",
        ]
    );
    assert_eq!(all.query.returned, 4);
    // Tie at 2 calls: claude/Read, then codex/exec_command, then codex/read_file (runtime ASC, tool_name ASC).
    assert_eq!(all.query.rows[0]["runtime"], "claude");
    assert_eq!(all.query.rows[0]["call_role"], "agent.tool_call");
    assert_eq!(all.query.rows[0]["tool_name"], "Read");
    assert_eq!(all.query.rows[0]["calls"], 2);
    assert_eq!(all.query.rows[0]["sessions"], 1);
    assert_eq!(all.query.rows[0]["calls_with_output"], 2);
    assert_eq!(all.query.rows[0]["outcomes_reported"], 2);
    assert_eq!(all.query.rows[0]["failed_calls"], 1);
    assert!(
        all.query.rows[0]["last_occurred_utc"]
            .as_str()
            .expect("utc")
            .ends_with('Z')
    );

    assert_eq!(all.query.rows[1]["runtime"], "codex");
    assert_eq!(all.query.rows[1]["call_role"], "agent.tool_call.shell");
    assert_eq!(all.query.rows[1]["tool_name"], "exec_command");
    assert_eq!(all.query.rows[1]["calls"], 2);
    assert_eq!(all.query.rows[1]["sessions"], 2);
    assert_eq!(all.query.rows[1]["calls_with_output"], 2);
    assert_eq!(all.query.rows[1]["outcomes_reported"], 2);
    assert_eq!(all.query.rows[1]["failed_calls"], 1);

    // codex/read_file: 2 calls, 1 linked output (item 16), 0 reported outcomes (no failed/exit_code), 0 failed.
    assert_eq!(all.query.rows[2]["runtime"], "codex");
    assert_eq!(all.query.rows[2]["call_role"], "agent.tool_call");
    assert_eq!(all.query.rows[2]["tool_name"], "read_file");
    assert_eq!(all.query.rows[2]["calls"], 2);
    assert_eq!(all.query.rows[2]["calls_with_output"], 1);
    assert_eq!(all.query.rows[2]["outcomes_reported"], 0);
    assert_eq!(all.query.rows[2]["failed_calls"], 0);

    // claude/Bash: 1 call, 1 linked output, 1 reported outcome (exit_code=1), 1 failed.
    assert_eq!(all.query.rows[3]["runtime"], "claude");
    assert_eq!(all.query.rows[3]["call_role"], "agent.tool_call.shell");
    assert_eq!(all.query.rows[3]["tool_name"], "Bash");
    assert_eq!(all.query.rows[3]["calls"], 1);
    assert_eq!(all.query.rows[3]["calls_with_output"], 1);
    assert_eq!(all.query.rows[3]["outcomes_reported"], 1);
    assert_eq!(all.query.rows[3]["failed_calls"], 1);

    // 2. `include_failures=false` omits output/outcome/failure columns and avoids joining `tool.output`.
    let no_fail_render =
        render_template(tu, &store, &["include_failures=false".to_owned()]).expect("render fast");
    assert_eq!(no_fail_render.default_limit, 100);
    assert!(!no_fail_render.sql.contains("LEFT JOIN"));
    assert!(!no_fail_render.sql.contains("tool.output"));
    let no_fail = execute_template(
        tu,
        &store,
        &["include_failures=false".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("execute without failures");
    assert!(!no_fail.query.columns.iter().any(|c| {
        matches!(
            c.as_str(),
            "calls_with_output" | "outcomes_reported" | "failed_calls"
        )
    }));
    assert_eq!(no_fail.query.returned, 4);

    // 3. Filters: runtime, session, since, until.
    let claude_only = execute_template(
        tu,
        &store,
        &["runtime=claude".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("runtime filter");
    assert_eq!(claude_only.query.returned, 2);
    assert!(
        claude_only
            .query
            .rows
            .iter()
            .all(|row| row["runtime"] == "claude")
    );

    let session_only = execute_template(tu, &store, &["session=3".to_owned()], None, TEST_BUDGET)
        .expect("session filter");
    assert_eq!(session_only.query.returned, 2);
    assert!(
        session_only
            .query
            .rows
            .iter()
            .all(|row| row["sessions"] == 1 && row["failed_calls"] == 0)
    );

    let windowed = execute_template(
        tu,
        &store,
        &[
            "since=1763600004000".to_owned(),
            "until=1763700001500".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("time window filter");
    assert_eq!(windowed.query.returned, 2);

    // 4. `--render` + `EXPLAIN QUERY PLAN` verifies pre-GROUP-BY `MATERIALIZE tool_rows`,
    // covering `items_session_role_tool`, and indexed `items_call_item_id` lookup once
    // planner stats are populated (as `index sync` and index upgrade always do).
    store
        .analyze_domain_query_planner()
        .expect("analyze planner stats");
    for params in [
        vec![],
        vec!["runtime=codex".to_owned()],
        vec!["session=1".to_owned()],
        vec![
            "runtime=codex".to_owned(),
            "include_failures=false".to_owned(),
        ],
    ] {
        let rendered = render_template(tu, &store, &params).expect("render tool-usage");
        let plan = explain_plan(&store, &rendered.sql, &rendered.params);
        assert!(
            plan.contains("MATERIALIZE tool_rows"),
            "tool-usage ({params:?}) should materialize narrow tool_rows before GROUP BY; plan:\n{plan}"
        );
        assert!(
            plan.contains("USING COVERING INDEX items_session_role_tool"),
            "tool-usage ({params:?}) should read calls via USING COVERING INDEX items_session_role_tool; plan:\n{plan}"
        );
        if !params.iter().any(|p| p == "include_failures=false") {
            assert!(
                plan.contains("items_call_item_id"),
                "tool-usage ({params:?}) should probe items_call_item_id; plan:\n{plan}"
            );
        }
    }

    // 5. Verify `min_format = 2` executes cleanly against a Format 2/3 read-only database.
    let legacy_path = dir.path().join("legacy-v3.sqlite");
    let legacy_store = Store::open(&legacy_path).expect("open legacy fixture");
    seed_rich_fixture(&legacy_store);
    legacy_store
        .connection()
        .execute_batch(
            "DROP TABLE item_search;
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
             PRAGMA user_version = 3;",
        )
        .expect("downgrade to format 3");
    drop(legacy_store);

    let legacy_ro = Store::open_read_only(&legacy_path).expect("open format 3 read-only");
    assert_eq!(legacy_ro.storage_format().expect("format"), 3);
    let legacy_res = execute_template(tu, &legacy_ro, &[], None, TEST_BUDGET)
        .expect("tool-usage on format 3 read-only");
    assert_eq!(legacy_res.query.returned, 1);
    assert_eq!(legacy_res.query.rows[0]["tool_name"], "exec_command");
    assert_eq!(legacy_res.query.rows[0]["calls_with_output"], 1);
    assert_eq!(legacy_res.query.rows[0]["outcomes_reported"], 1);
    assert_eq!(legacy_res.query.rows[0]["failed_calls"], 1);
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies search-tool-calls header metadata, conditional SQL rendering branches, and Format 5 rejection"
)]
fn search_tool_calls_parses_renders_and_enforces_min_format_6() {
    let dir = tempdir().expect("tempdir");
    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");
    let stc = registry
        .get("search-tool-calls")
        .expect("search-tool-calls");

    assert_eq!(stc.parsed.header.name, "search-tool-calls");
    assert_eq!(stc.parsed.header.min_format, 6);
    assert_eq!(stc.parsed.header.default_limit, 20);
    let param_names: BTreeSet<&str> = stc
        .parsed
        .header
        .params
        .keys()
        .map(String::as_str)
        .collect();
    let expected_params: BTreeSet<&str> = [
        "query",
        "tool_name",
        "runtime",
        "session",
        "exclude_session",
        "since",
        "until",
        "failed_only",
        "include_provenance",
        "max_chars",
    ]
    .into_iter()
    .collect();
    assert_eq!(param_names, expected_params);

    // 1. Bare rendering (no optional flags) lists calls without FTS and includes runtime/native_id.
    let mut bare_flags = BTreeMap::new();
    bare_flags.insert("max_chars".to_owned(), true);
    let bare_sql = render_nodes(&stc.parsed.nodes, &bare_flags, &BTreeMap::new());
    assert!(bare_sql.contains("FROM items AS c"), "{bare_sql}");
    assert!(!bare_sql.contains("tool_call_search"), "{bare_sql}");
    assert!(bare_sql.contains("s.runtime"), "{bare_sql}");
    assert!(bare_sql.contains("s.native_id"), "{bare_sql}");
    assert!(
        bare_sql.contains("substr(c.input_text, 1, :max_chars) AS input_preview"),
        "{bare_sql}"
    );
    assert!(
        bare_sql.contains("json_extract(o.semantic, '$.value.call_item_id') = +c.item_id"),
        "{bare_sql}"
    );
    assert!(!bare_sql.contains("record_ids"), "{bare_sql}");
    assert!(
        bare_sql.contains("ORDER BY c.occurred_at DESC, c.item_id DESC"),
        "{bare_sql}"
    );

    // 2. Full query rendering uses tool_call_search(search_query(:query)), exact check,
    // match-centered snippet, provenance, and single-session column elision.
    let mut full_flags = BTreeMap::new();
    for key in [
        "query",
        "tool_name",
        "runtime",
        "session",
        "exclude_session",
        "since",
        "until",
        "failed_only",
        "include_provenance",
        "max_chars",
    ] {
        full_flags.insert(key.to_owned(), true);
    }
    let full_sql = render_nodes(&stc.parsed.nodes, &full_flags, &BTreeMap::new());
    assert!(
        full_sql.contains("FROM tool_call_search(search_query(:query)) AS fts"),
        "{full_sql}"
    );
    assert!(
        full_sql.contains("instr(lower(COALESCE(c.input_text, '')), lower(:query)) > 0"),
        "{full_sql}"
    );
    assert!(
        full_sql
            .contains("search_snippet(c.input_text, NULL, :max_chars, :query) AS input_preview"),
        "{full_sql}"
    );
    assert!(!full_sql.contains("s.runtime"), "{full_sql}");
    assert!(!full_sql.contains("s.native_id"), "{full_sql}");
    assert!(full_sql.contains("record_ids"), "{full_sql}");
    assert!(
        full_sql.contains("json_extract(o.semantic, '$.value.failed') = 1"),
        "{full_sql}"
    );

    // 3. Format 5 read-only database is rejected cleanly by min_format = 6.
    let v5_path = dir.path().join("legacy-v5.sqlite");
    let v5_store = Store::open(&v5_path).expect("open store");
    seed_rich_fixture(&v5_store);
    if v5_store.storage_format().expect("format") >= 6 {
        v5_store
            .connection()
            .execute_batch("DROP TABLE IF EXISTS tool_call_search; PRAGMA user_version = 5;")
            .expect("downgrade to format 5");
    }
    drop(v5_store);
    let v5_ro = Store::open_read_only(&v5_path).expect("open format 5 read-only");
    assert_eq!(v5_ro.storage_format().expect("format"), 5);
    let err = render_template(stc, &v5_ro, &[]).expect_err("reject format 5");
    assert!(
        err.to_string().contains("requires Storage Format 6"),
        "{err}"
    );
    assert!(
        err.to_string().contains("trace-index index sync"),
        "Format 5 rejection should include in-place upgrade hint: {err}"
    );
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies search-tool-calls FTS candidate lookup, exact verification, filters, provenance, and EXPLAIN QUERY PLAN on Format 6"
)]
fn search_tool_calls_executes_cleanly_and_uses_indexes() {
    let dir = tempdir().expect("tempdir");
    let mut store = Store::open(&dir.path().join("index.sqlite")).expect("open store");
    assert!(
        store.storage_format().expect("format") >= 6,
        "search-tool-calls execution test requires Storage Format 6 (`tool_call_search`)"
    );
    seed_rich_fixture(&store);

    let long_args = format!(
        r#"{{"path":"/workspace/notes.md","content":"{}needle_tail_token{}"}}"#,
        "padding context ".repeat(30),
        " trailing".repeat(10)
    );
    store
        .connection()
        .execute_batch(&format!(
            r#"
            INSERT INTO domain_loops(id, session_id, source_id, ordinal, session_position, start_record_id)
            VALUES (3, 2, 2, 0, 0, 6);
            INSERT INTO content_blobs(id, hash, text, full_bytes, estimated_tokens)
            VALUES (5, X'05', 'ok', 2, 1);
            INSERT INTO domain_items(id, session_id, source_id, loop_id, loop_position, occurred_at, semantic)
            VALUES
                (6, 1, 1, 2, 1, 1763500005000,
                 json('{{"role":"agent.tool_call","value":{{"tool_name":"read_file","arguments":{{"path":"/workspace/src/target_module.rs","mode":"full"}}}},"evidence_strength":"structural"}}')),
                (7, 1, 1, 2, 2, 1763500006000,
                 json('{{"role":"tool.output","value":{{"call_item_id":6,"exit_code":0,"failed":false,"duration_ms":15,"text":{{"blob_id":5}}}},"evidence_strength":"structural"}}')),
                (8, 2, 2, 3, 0, 1763600005000,
                 json('{{"role":"agent.tool_call","value":{{"tool_name":"write_file","arguments":{long_args}}},"evidence_strength":"structural"}}')),
                (9, 2, 2, 3, 1, 1763600006000,
                 json('{{"role":"agent.tool_call","value":{{"tool_name":"search_files","arguments":{{"pattern":"unrelated_arg"}}}},"evidence_strength":"structural"}}'));
            INSERT INTO item_records(item_id, record_id) VALUES (6, 5), (7, 5), (8, 6), (9, 6);
            INSERT INTO tool_call_search(rowid, input_text) VALUES
                (3, 'cargo test locked'),
                (6, 'workspace src target_module target module rs full phantom_token'),
                (8, 'workspace notes md padding context needle_tail_token needle tail token trailing'),
                (9, 'unrelated_arg unrelated arg');
            "#
        ))
        .expect("seed format 6 tool_call_search fixture");
    store
        .analyze_domain_query_planner()
        .expect("analyze planner stats");

    let registry = TemplateRegistry::load(&dir.path().join("config.toml")).expect("registry");
    let stc = registry
        .get("search-tool-calls")
        .expect("search-tool-calls");

    // 1. Bare list: returns all 4 tool calls in recency order with exact public columns.
    let all =
        execute_template(stc, &store, &[], None, TEST_BUDGET).expect("bare search-tool-calls");
    assert_eq!(all.query.returned, 4);
    assert_eq!(
        all.query.columns,
        vec![
            "item_id",
            "session_id",
            "runtime",
            "native_id",
            "loop_id",
            "occurred_at",
            "occurred_utc",
            "call_role",
            "tool_name",
            "input_preview",
            "output_item_id",
            "exit_code",
            "failed",
            "duration_ms",
        ]
    );
    assert_eq!(all.query.rows[0]["item_id"], 9);
    assert_eq!(all.query.rows[1]["item_id"], 8);
    assert_eq!(all.query.rows[2]["item_id"], 6);
    assert_eq!(all.query.rows[3]["item_id"], 3);
    assert_eq!(all.query.rows[2]["output_item_id"], 7);
    assert_eq!(all.query.rows[2]["duration_ms"], 15);
    assert!(all.query.rows[1]["output_item_id"].is_null());

    // 2. Query matches bounded input with match-centered preview and case-insensitive exact check.
    let tail_hit = execute_template(
        stc,
        &store,
        &[
            "query=needle_tail_token".to_owned(),
            "max_chars=60".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("query tail hit");
    assert_eq!(tail_hit.query.returned, 1);
    assert_eq!(tail_hit.query.rows[0]["item_id"], 8);
    let preview = tail_hit.query.rows[0]["input_preview"]
        .as_str()
        .expect("input_preview");
    assert!(preview.contains("needle_tail_token"), "{preview}");
    assert!(preview.chars().count() <= 60, "{preview}");

    let ci_hit = execute_template(
        stc,
        &store,
        &["query=TARGET_MODULE".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("case-insensitive query");
    assert_eq!(ci_hit.query.returned, 1);
    assert_eq!(ci_hit.query.rows[0]["item_id"], 6);

    // 3. Exact substring verification drops FTS false-positive candidates.
    let false_pos = execute_template(
        stc,
        &store,
        &["query=phantom_token".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("false positive filtered");
    assert_eq!(false_pos.query.returned, 0);

    // 4. `query` does NOT search `tool_name`; `tool_name` parameter filters by tool name.
    let by_query_tool_name = execute_template(
        stc,
        &store,
        &["query=search_files".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("query does not match tool_name");
    assert_eq!(by_query_tool_name.query.returned, 0);

    let by_tool_name = execute_template(
        stc,
        &store,
        &["tool_name=search_files".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("tool_name filter");
    assert_eq!(by_tool_name.query.returned, 1);
    assert_eq!(by_tool_name.query.rows[0]["item_id"], 9);

    // 5. failed_only, runtime, exclude_session, session (omits runtime/native_id), provenance, time bounds.
    let failed = execute_template(
        stc,
        &store,
        &["failed_only=true".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("failed_only");
    assert_eq!(failed.query.returned, 1);
    assert_eq!(failed.query.rows[0]["item_id"], 3);
    assert_eq!(failed.query.rows[0]["exit_code"], 101);
    assert_eq!(failed.query.rows[0]["failed"], 1);

    let by_runtime = execute_template(
        stc,
        &store,
        &["runtime=claude".to_owned(), "exclude_session=1".to_owned()],
        None,
        TEST_BUDGET,
    )
    .expect("runtime + exclude_session");
    assert_eq!(by_runtime.query.returned, 2);

    let single_session = execute_template(
        stc,
        &store,
        &[
            "session=1".to_owned(),
            "include_provenance=true".to_owned(),
            "since=1763500003000".to_owned(),
            "until=1763500006000".to_owned(),
        ],
        None,
        TEST_BUDGET,
    )
    .expect("single session + provenance + time bounds");
    assert_eq!(single_session.query.returned, 1);
    assert_eq!(single_session.query.rows[0]["item_id"], 6);
    assert!(!single_session.query.columns.iter().any(|c| c == "runtime"));
    assert!(
        !single_session
            .query
            .columns
            .iter()
            .any(|c| c == "native_id")
    );
    assert!(
        single_session
            .query
            .columns
            .iter()
            .any(|c| c == "record_ids")
    );

    // 6. Query plans: verify indexed lookup and call_item_id probe (never full-scan domain_items).
    for (params, expected_plan_needle, expect_no_sort) in [
        (
            vec!["query=cargo".to_owned()],
            "SCAN fts VIRTUAL TABLE INDEX",
            false,
        ),
        (
            vec!["tool_name=read_file".to_owned()],
            "items_tool_name",
            true,
        ),
        (vec!["session=1".to_owned()], "items_session", true),
        (vec![], "items_occurred", true),
    ] {
        let rendered = render_template(stc, &store, &params).expect("render search-tool-calls");
        let plan = explain_plan(&store, &rendered.sql, &rendered.params);
        assert!(
            plan.contains(expected_plan_needle),
            "search-tool-calls ({params:?}) should use {expected_plan_needle}; plan:\n{plan}"
        );
        assert!(
            plan.contains("items_call_item_id"),
            "search-tool-calls ({params:?}) should probe items_call_item_id; plan:\n{plan}"
        );
        if expect_no_sort {
            assert!(
                !plan.contains("USE TEMP B-TREE FOR ORDER BY"),
                "search-tool-calls ({params:?}) should stream reverse occurred_at without temp B-tree sort; plan:\n{plan}"
            );
        }
        assert!(
            !plan.contains("SCAN domain_items"),
            "search-tool-calls ({params:?}) must not full-scan domain_items; plan:\n{plan}"
        );
    }
}

fn explain_plan(
    store: &Store,
    sql: &str,
    params: &BTreeMap<String, crate::interface::query::SqlParamValue>,
) -> String {
    let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let report = query_sql_with_params(store, &explain_sql, params, TEST_BUDGET)
        .expect("explain query plan");
    report
        .rows
        .iter()
        .filter_map(|row| row.get("detail").and_then(serde_json::Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn collect_cte_names(sql: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let tokens: Vec<&str> = sql
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '(' | ')' | ','))
        .filter(|tok| !tok.is_empty())
        .collect();
    for window in tokens.windows(3) {
        if window[1].eq_ignore_ascii_case("AS")
            && (window[0]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_'))
        {
            // Check whether this looks like a CTE header (preceded by WITH or `)`).
            names.insert(window[0].to_ascii_lowercase());
        }
    }
    names
}

fn collect_from_join_targets(sql: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let cleaned = sql
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join(" ");
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    for index in 0..tokens.len() {
        let keyword = tokens[index];
        if (keyword.eq_ignore_ascii_case("FROM") || keyword.eq_ignore_ascii_case("JOIN"))
            && let Some(next) = tokens.get(index + 1)
        {
            let candidate = next
                .split('(')
                .next()
                .unwrap_or("")
                .trim_matches(|ch: char| matches!(ch, '"' | '\'' | ',' | ';'));
            if !candidate.is_empty() && !candidate.starts_with('(') {
                targets.push(candidate.to_ascii_lowercase());
            }
        }
    }
    targets
}
