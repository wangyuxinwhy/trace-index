//! `TraeX` and `WorkBuddy` contracts exercised through the compiled CLI.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

fn command(root: &Path, args: &[&str]) -> Value {
    let config = root.join("config.toml");
    if !config.exists() {
        fs::write(&config, "schema_version = 1\n").unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_trace-index"))
        .env_remove("TRACE_INDEX_CONFIG")
        .env_remove("TRACE_INDEX_DB")
        .env_remove("TRACE_INDEX_METADATA_DB")
        .env("TRACE_INDEX_NO_UPDATE_CHECK", "1")
        .env("XDG_CACHE_HOME", root.join("cache"))
        .arg("--config")
        .arg(config)
        .arg("--metadata-db")
        .arg(root.join("metadata.sqlite"))
        .arg("--db")
        .arg(root.join("index.sqlite"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"].clone()
}

fn write_jsonl(path: &Path, records: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    fs::write(path, text).unwrap();
}

fn sync(root: &Path, source: &Path) -> Value {
    command(
        root,
        &[
            "index",
            "sync",
            "--include-sources",
            source.to_str().unwrap(),
        ],
    )
}

fn query(root: &Path, sql: &str) -> Value {
    command(root, &["query", "run", sql])["rows"].clone()
}

#[test]
fn ordinary_sync_redetects_unchanged_legacy_sources_once() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let sources = root.join("sources");
    for (runtime, provider) in [("traex", "trae"), ("codex", "openai")] {
        write_jsonl(
            &sources.join(format!("{runtime}.jsonl")),
            &[
                json!({"type":"session_meta","payload":{"id":runtime,"cwd":"/workspace","model_provider":provider}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"Inspect repository"}}),
                json!({"type":"event_msg","payload":{"type":"agent_message","phase":"final_answer","message":"Repository inspected"}}),
            ],
        );
    }
    write_jsonl(
        &sources.join("workbuddy.jsonl"),
        &[
            json!({"type":"message","sessionId":"workbuddy","role":"user","content":[{"type":"input_text","text":"Inspect repository"}]}),
            json!({"type":"message","sessionId":"workbuddy","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Repository inspected"}]}),
        ],
    );
    write_jsonl(
        &sources.join("claude.jsonl"),
        &[
            json!({"type":"custom-title","sessionId":"claude","customTitle":"Retained title"}),
            json!({"type":"user","sessionId":"claude","uuid":"request","promptId":"prompt-1","origin":{"kind":"human"},"message":{"role":"user","content":"Inspect repository"}}),
            json!({"type":"assistant","sessionId":"claude","uuid":"answer","parentUuid":"request","message":{"role":"assistant","content":[{"type":"text","text":"Repository inspected"}],"stop_reason":"end_turn"}}),
        ],
    );
    assert_eq!(sync(root, &sources)["indexed_files"], 4);
    let codex_ids = query(
        root,
        "SELECT item_id,record_ids FROM items i JOIN sessions s USING(session_id) WHERE s.runtime='codex' ORDER BY item_id",
    );
    // Reproduce the old persisted classifications and missing projections,
    // retaining the exact Source bytes, mtime, and indexing checkpoints.
    let database = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
    database.execute_batch(
        "PRAGMA foreign_keys=ON;
         DELETE FROM domain_items WHERE session_id IN (SELECT id FROM domain_sessions WHERE native_id IN ('workbuddy','claude'));
         DELETE FROM domain_loops WHERE session_id IN (SELECT id FROM domain_sessions WHERE native_id IN ('workbuddy','claude'));
         UPDATE trace_sources SET adapter=CASE adapter WHEN 'traex' THEN 'codex' WHEN 'workbuddy' THEN 'claude' WHEN 'claude' THEN 'workbuddy' ELSE adapter END;
         UPDATE domain_sessions SET runtime=CASE native_id WHEN 'traex' THEN 'codex' WHEN 'workbuddy' THEN 'claude' WHEN 'claude' THEN 'workbuddy' ELSE runtime END;"
    ).unwrap();
    let has_revision = database
        .prepare("SELECT 1 FROM pragma_table_info('trace_sources') WHERE name='adapter_revision'")
        .unwrap()
        .exists([])
        .unwrap();
    if has_revision {
        database
            .execute_batch("ALTER TABLE trace_sources DROP COLUMN adapter_revision")
            .unwrap();
    }
    drop(database);
    let upgraded = sync(root, &sources);
    assert_eq!(upgraded["failed_files"], 0);
    assert_eq!(upgraded["rebuilt_files"], 3);
    assert_eq!(upgraded["unchanged_files"], 1);
    assert_eq!(
        query(
            root,
            "SELECT runtime,native_id,count(item_id) AS items FROM sessions LEFT JOIN items USING(session_id) GROUP BY session_id ORDER BY runtime"
        ),
        json!([
            {"runtime":"claude","native_id":"claude","items":2},
            {"runtime":"codex","native_id":"codex","items":2},
            {"runtime":"traex","native_id":"traex","items":2},
            {"runtime":"workbuddy","native_id":"workbuddy","items":2}
        ])
    );
    assert_eq!(
        query(
            root,
            "SELECT item_id,record_ids FROM items i JOIN sessions s USING(session_id) WHERE s.runtime='codex' ORDER BY item_id"
        ),
        codex_ids
    );
    let noop = sync(root, &sources);
    assert_eq!(noop["unchanged_files"], 4);
    assert_eq!(noop["indexed_records"], 0);
    assert_eq!(noop["metrics"]["processed_bytes"], 0);
    assert_eq!(noop["metrics"]["fingerprint_bytes"], 0);
}

#[test]
fn failed_redetection_preserves_evidence_and_retries_on_the_next_sync() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join("session.jsonl");
    write_jsonl(
        &source,
        &[
            json!({"type":"message","sessionId":"retry","role":"user","content":[{"text":"Inspect repository"}]}),
            json!({"type":"message","sessionId":"retry","role":"assistant","status":"completed","content":[{"text":"Repository inspected"}]}),
        ],
    );
    assert_eq!(sync(root, &source)["indexed_items"], 2);
    let original = fs::read(&source).unwrap();
    let identities = query(
        root,
        "SELECT item_id,record_ids FROM items ORDER BY item_id",
    );
    let database = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
    database
        .execute("UPDATE trace_sources SET adapter_revision=0", [])
        .unwrap();
    fs::write(&source, "malformed opening record\n").unwrap();
    let failed = sync(root, &source);
    assert_eq!(failed["skipped_files"], 1);
    assert_eq!(
        query(
            root,
            "SELECT item_id,record_ids FROM items ORDER BY item_id"
        ),
        identities
    );
    assert_eq!(
        database
            .query_row("SELECT adapter_revision FROM trace_sources", [], |r| r
                .get::<_, u32>(0))
            .unwrap(),
        0
    );
    fs::write(&source, original).unwrap();
    let retry = sync(root, &source);
    assert_eq!(retry["unchanged_files"], 1);
    assert_eq!(
        query(
            root,
            "SELECT item_id,record_ids FROM items ORDER BY item_id"
        ),
        identities
    );
    assert!(
        database
            .query_row("SELECT adapter_revision FROM trace_sources", [], |r| r
                .get::<_, u32>(0))
            .unwrap()
            > 0
    );
    assert_eq!(sync(root, &source)["metrics"]["fingerprint_bytes"], 0);
}

#[test]
fn claude_title_opening_preserves_conversation_in_native_and_copied_sources() {
    for relative in [
        ".claude/projects/repo/session.jsonl",
        "copied-session.jsonl",
    ] {
        let temporary = TempDir::new().unwrap();
        let root = temporary.path();
        let source = root.join(relative);
        write_jsonl(
            &source,
            &[
                json!({"type":"custom-title","customTitle":"Previous title","sessionId":"claude-session"}),
                json!({"type":"user","sessionId":"claude-session","uuid":"request","parentUuid":null,"promptId":"prompt-1","origin":{"kind":"human"},"message":{"role":"user","content":[{"type":"text","text":"Inspect this repository"}]}}),
                json!({"type":"assistant","sessionId":"claude-session","uuid":"answer","parentUuid":"request","message":{"role":"assistant","model":"claude-model","content":[{"type":"text","text":"Repository inspected"}],"stop_reason":"end_turn"}}),
            ],
        );
        let report = sync(root, &source);
        assert_eq!(report["failed_files"], 0);
        assert_eq!(report["indexed_records"], 3);
        assert_eq!(report["indexed_items"], 2);
        assert_eq!(
            query(root, "SELECT runtime,native_id FROM sessions"),
            json!([{"runtime":"claude","native_id":"claude-session"}])
        );
        assert_eq!(
            query(
                root,
                "SELECT json_extract(i.semantic,'$.role') AS role,b.text FROM items i JOIN blobs b ON b.blob_id=json_extract(i.semantic,'$.value.text.blob_id') ORDER BY i.item_id"
            ),
            json!([
                {"role":"human.request","text":"Inspect this repository"},
                {"role":"agent.final_answer","text":"Repository inspected"}
            ])
        );
    }
}

#[test]
fn traex_projects_codex_events_and_appended_history_mutations() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join(".trae/cli/sessions/2026/12/02/rollout.jsonl");
    write_jsonl(
        &source,
        &[
            json!({"type":"session_meta","timestamp":"2026-12-02T00:00:00Z","payload":{"id":"traex-session","cwd":"/workspace","model_provider":"trae"}}),
            json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"run checks"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"run checks"}]}}),
            json!({"type":"history_mutation","payload":{"operation":"append","items":[
                {"type":"function_call","call_id":"call-1","name":"exec","arguments":"{\"command\":[\"bash\",\"-lc\",\"printf ok | cat\"]}"},
                {"type":"function_call_output","call_id":"call-1","output":[{"type":"input_text","text":"Exit code: 0\nOutput:\nok"}]}
            ]}}),
            json!({"type":"event_msg","payload":{"type":"agent_message","phase":"final_answer","message":"checks passed"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","last_agent_message":"checks passed"}}),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(
            root,
            "SELECT runtime,native_id,working_directory FROM sessions"
        ),
        json!([{"runtime":"traex","native_id":"traex-session","working_directory":"/workspace"}])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.role') AS role FROM items ORDER BY item_id"
        ),
        json!([
            {"role":"human.request"},
            {"role":"agent.tool_call"},
            {"role":"tool.output"},
            {"role":"agent.final_answer"}
        ])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.value.exit_code') AS exit_code FROM items WHERE json_extract(semantic,'$.role')='tool.output'"
        ),
        json!([{"exit_code":0}])
    );
}

#[test]
fn workbuddy_unwraps_user_queries_and_projects_tools_and_titles() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join(".workbuddy/projects/workspace/session.jsonl");
    let shared = json!({"sessionId":"workbuddy-session","cwd":"/workspace","timestamp":1000});
    let record = |mut value: Value| {
        value
            .as_object_mut()
            .unwrap()
            .extend(shared.as_object().unwrap().clone());
        value
    };
    write_jsonl(
        &source,
        &[
            record(json!({"type":"ai-title","title":"Generated title"})),
            record(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"<system-reminder>runtime context</system-reminder>\n<user_query>inspect workspace</user_query>"}],"providerData":{"agent":"cli"}}),
            ),
            record(
                json!({"type":"reasoning","rawContent":[{"type":"reasoning_text","text":"inspect first"}],"providerData":{"model":"test-model"}}),
            ),
            record(
                json!({"type":"function_call","callId":"call-1","name":"Bash","arguments":{"command":"printf ok | cat"}}),
            ),
            record(
                json!({"type":"function_call_result","callId":"call-1","name":"Bash","output":{"type":"text","text":"ok\nExit Code: 0"},"providerData":{"toolResult":{"rawResponse":{"exitCode":0}}}}),
            ),
            record(
                json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"workspace inspected"}],"providerData":{"model":"test-model"}}),
            ),
            record(json!({"type":"custom-title","title":"Workspace inspection"})),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(root, "SELECT runtime,native_id,name FROM sessions"),
        json!([{"runtime":"workbuddy","native_id":"workbuddy-session","name":"Workspace inspection"}])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.role') AS role FROM items ORDER BY item_id"
        ),
        json!([
            {"role":"runtime.context"},
            {"role":"human.request"},
            {"role":"agent.reasoning"},
            {"role":"agent.tool_call.shell"},
            {"role":"tool.output"},
            {"role":"agent.final_answer"}
        ])
    );
    assert_eq!(
        query(
            root,
            "SELECT b.text FROM items i JOIN blobs b ON b.blob_id=json_extract(i.semantic,'$.value.text.blob_id') WHERE json_extract(i.semantic,'$.role')='human.request'"
        ),
        json!([{"text":"inspect workspace"}])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.value.exit_code') AS exit_code FROM items WHERE json_extract(semantic,'$.role')='tool.output'"
        ),
        json!([{"exit_code":0}])
    );
}

fn wb(mut value: Value) -> Value {
    value.as_object_mut().unwrap().extend(
        json!({"sessionId":"wb-session","cwd":"/workspace","timestamp":1000})
            .as_object()
            .unwrap()
            .clone(),
    );
    value
}

fn append(path: &Path, records: &[Value]) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    for record in records {
        writeln!(file, "{record}").unwrap();
    }
}

#[test]
fn workbuddy_append_reclassifies_a_candidate_without_completing_a_running_loop() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join("session.jsonl");
    write_jsonl(
        &source,
        &[
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"check project"}]}),
            ),
            wb(
                json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"checking project"}]}),
            ),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    let identities = query(
        root,
        "SELECT item_id,record_ids FROM items ORDER BY item_id",
    );
    assert_eq!(
        query(
            root,
            "SELECT count(*) AS n FROM items WHERE json_extract(semantic,'$.role')='agent.final_answer'"
        ),
        json!([{"n":1}])
    );
    append(
        &source,
        &[
            wb(
                json!({"type":"function_call","callId":"check","name":"Bash","arguments":"{\"command\":\"pwd\"}"}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"check","name":"Bash","output":{"text":"/workspace\nExit Code: 0","type":"text"}}),
            ),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(
            root,
            "SELECT item_id,record_ids FROM items ORDER BY item_id LIMIT 2"
        ),
        identities
    );
    assert_eq!(
        query(
            root,
            "SELECT count(*) AS n FROM items WHERE json_extract(semantic,'$.role')='agent.final_answer'"
        ),
        json!([{"n":0}])
    );
    assert_eq!(query(root, "SELECT end FROM loops"), json!([{"end":null}]));
    assert_eq!(
        query(
            root,
            "SELECT json_extract(o.semantic,'$.value.call_item_id')=c.item_id AS linked FROM items o JOIN items c ON json_extract(c.semantic,'$.role')='agent.tool_call.shell' WHERE json_extract(o.semantic,'$.role')='tool.output'"
        ),
        json!([{"linked":1}])
    );

    let final_record = wb(json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"project checked"}]})).to_string();
    fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(final_record.as_bytes())
        .unwrap();
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(root, "SELECT count(*) AS n FROM records"),
        json!([{"n":4}])
    );
    fs::OpenOptions::new()
        .append(true)
        .open(&source)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(root, "SELECT count(*) AS n FROM records"),
        json!([{"n":5}])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.evidence_strength') AS strength FROM items WHERE json_extract(semantic,'$.role')='agent.final_answer'"
        ),
        json!([{"strength":"heuristic"}])
    );
    assert_eq!(sync(root, &source)["indexed_records"], 0);
    assert_evidence_and_search(root);
}

#[test]
fn workbuddy_separates_compaction_context_errors_and_unfinished_text() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join("session.jsonl");
    write_jsonl(
        &source,
        &[
            wb(
                json!({"type":"message","role":"system","content":[{"type":"input_text","text":"runtime instructions"}]}),
            ),
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"context"}],"providerData":{"isMeta":true}}),
            ),
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"request"}]}),
            ),
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"summary"}],"providerData":{"isCompactInternal":true}}),
            ),
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"internal notice"}],"providerData":{"skipRun":true}}),
            ),
            wb(
                json!({"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"checking"}]}),
            ),
            wb(
                json!({"type":"message","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"aborted"}],"providerData":{"skipRun":true,"error":{"message":"connection reset"}}}),
            ),
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"retry"}]}),
            ),
            wb(
                json!({"type":"message","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"partial reply"}]}),
            ),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.role') AS role FROM items ORDER BY item_id"
        ),
        json!([
            {"role":"runtime.instructions"}, {"role":"runtime.context"}, {"role":"human.request"},
            {"role":"runtime.compaction_summary"}, {"role":"runtime.notice"}, {"role":"agent.commentary"},
            {"role":"runtime.notice"}, {"role":"human.request"}, {"role":"agent.commentary"}
        ])
    );
    assert_eq!(
        query(root, "SELECT end FROM loops ORDER BY session_position"),
        json!([{"end":null},{"end":null}])
    );
    assert_eq!(
        query(
            root,
            "SELECT count(*) AS n FROM items WHERE loop_id IS NULL"
        ),
        json!([{"n":2}])
    );
}

#[test]
fn workbuddy_does_not_infer_shell_or_exit_status_from_unrelated_tool_text() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join("session.jsonl");
    write_jsonl(
        &source,
        &[
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_image","image_url":"https://example.invalid/image"}]}),
            ),
            wb(
                json!({"type":"function_call","callId":"read","name":"Read","arguments":{"command":"printf x"}}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"read","name":"Read","output":{"type":"text","text":"Exit Code: 7"}}),
            ),
            wb(
                json!({"type":"function_call","callId":"bash","name":"Bash","arguments":{"command":["printf","hello"]}}),
            ),
            wb(
                json!({"type":"function_call","callId":"exec","name":"exec","arguments":{"command":"printf hello"}}),
            ),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.value.has_images') AS images FROM items WHERE json_extract(semantic,'$.role')='human.request'"
        ),
        json!([{"images":1}])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.value.tool_name') AS name FROM items WHERE json_extract(semantic,'$.role')='agent.tool_call.shell'"
        ),
        json!([])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.value.exit_code') AS code FROM items WHERE json_extract(semantic,'$.role')='tool.output'"
        ),
        json!([{"code":null}])
    );
}

fn assert_evidence_and_search(root: &Path) {
    let record_id = query(
        root,
        "SELECT record_id FROM records WHERE source_position=1",
    )[0]["record_id"]
        .to_string();
    let inspected = command(root, &["record", "inspect", &record_id]);
    assert_eq!(inspected["raw_verified"], true);
    assert_eq!(inspected["representation"]["role"], "assistant");
    let hits = command(
        root,
        &[
            "query",
            "template",
            "run",
            "search-items",
            "-p",
            "query=project",
            "-p",
            "runtime=workbuddy",
        ],
    );
    assert_eq!(hits["rows"].as_array().unwrap().len(), 3);
}

#[test]
fn workbuddy_preserves_quoted_query_tags_and_only_structured_exit_status() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join("session.jsonl");
    let request = "Explain <user_query>x</user_query> markup";
    write_jsonl(
        &source,
        &[
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":request}]}),
            ),
            wb(
                json!({"type":"function_call","callId":"one","name":"Bash","arguments":{"command":"cat example.txt"}}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"one","name":"Bash","output":{"type":"text","text":"Exit Code: 7\nExit Code: 0"}}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"two","name":"Bash","output":{"type":"text","text":"Exit Code: 7"},"providerData":{"toolResult":{"rawResponse":{"exitCode":0}}}}),
            ),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(
            root,
            "SELECT b.text FROM items i JOIN blobs b ON b.blob_id=json_extract(i.semantic,'$.value.text.blob_id') WHERE json_extract(i.semantic,'$.role')='human.request'"
        ),
        json!([{"text":request}])
    );
    assert_eq!(
        query(
            root,
            "SELECT count(*) AS n FROM items WHERE json_extract(semantic,'$.role')='runtime.context'"
        ),
        json!([{"n":0}])
    );
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.value.exit_code') AS code,json_extract(semantic,'$.value.failed') AS failed FROM items WHERE json_extract(semantic,'$.role')='tool.output' ORDER BY item_id"
        ),
        json!([{"code":null,"failed":null},{"code":0,"failed":0}])
    );
}

#[test]
fn workbuddy_explicit_tool_errors_do_not_invent_process_exit_codes() {
    let temporary = TempDir::new().unwrap();
    let root = temporary.path();
    let source = root.join("session.jsonl");
    write_jsonl(
        &source,
        &[
            wb(
                json!({"type":"message","role":"user","content":[{"type":"input_text","text":"run checks"}]}),
            ),
            wb(
                json!({"type":"function_call","callId":"denied","name":"Bash","arguments":{"command":"python3 -m unittest"}}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"denied","name":"Bash","output":{"type":"text","text":"tool rejected"},"providerData":{"toolResult":{"error":"Permission denied"}}}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"unknown","name":"Read","output":{"type":"text","text":"Error: text only"},"providerData":{"toolResult":{"error":" "}}}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"null","name":"Read","output":{"type":"text","text":"Error: text only"},"providerData":{"toolResult":{"error":null}}}),
            ),
            wb(
                json!({"type":"function_call_result","callId":"wrapper-error","name":"Bash","output":{"type":"text","text":"wrapper failed after process exited"},"providerData":{"toolResult":{"error":"post-processing failed","rawResponse":{"exitCode":0}}}}),
            ),
        ],
    );
    assert_eq!(sync(root, &source)["failed_files"], 0);
    assert_eq!(
        query(
            root,
            "SELECT json_extract(semantic,'$.value.exit_code') AS code,json_extract(semantic,'$.value.failed') AS failed FROM items WHERE json_extract(semantic,'$.role')='tool.output' ORDER BY item_id"
        ),
        json!([{"code":null,"failed":1},{"code":null,"failed":null},{"code":null,"failed":null},{"code":0,"failed":1}])
    );
    assert_eq!(
        query(
            root,
            "SELECT count(*) AS n FROM items WHERE json_extract(semantic,'$.value.call_item_id') IS NOT NULL"
        ),
        json!([{"n":1}])
    );
}
