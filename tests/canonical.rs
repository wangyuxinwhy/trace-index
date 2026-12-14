//! End-to-end contract tests for `trace-index/v1` canonical JSONL and open
//! custom Runtime identifiers.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tempfile::tempdir;

fn cli() -> Command {
    Command::new(env!("CARGO_BIN_EXE_trace-index"))
}

fn run_json(args: &[&str]) -> Value {
    let output = cli().args(args).output().expect("execute trace-index");
    assert!(
        output.status.success(),
        "command failed ({args:?}):\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("parse JSON stdout")
}

fn write_jsonl(path: &Path, lines: &[Value]) {
    let mut body = String::new();
    for line in lines {
        body.push_str(&serde_json::to_string(line).expect("serialize JSONL line"));
        body.push('\n');
    }
    fs::write(path, body).expect("write JSONL");
}

fn write_fixture_pair(traces: &Path) -> (PathBuf, Vec<Value>) {
    let parent = traces.join("parent.jsonl");
    let child = traces.join("child.jsonl");

    let parent_initial = vec![
        json!({
            "format": "trace-index/v1",
            "type": "session",
            "runtime": "custom-ide",
            "id": "task-100",
            "ts": "2026-12-14T10:00:00Z",
            "name": "Refactor login flow",
            "cwd": "/workspace/app"
        }),
        json!({"type": "item", "role": "runtime.context", "scope": "session", "ts": 1_765_706_400_500_i64, "text": "branch=main"}),
        json!({"type": "loop_start", "id": "turn-1", "ts": "2026-12-14T10:00:01Z", "model": {"id": "model-a", "effort": "high"}}),
        json!({"type": "item", "role": "human.request", "ts": 1_765_706_401_100_i64, "text": "Inspect the auth module and delegate tests"}),
        json!({"type": "item", "role": "agent.reasoning", "ts": 1_765_706_401_200_i64, "text": "Checking auth files first"}),
        json!({"type": "item", "role": "agent.tool_call.shell", "call_id": "sh-1", "name": "bash", "cmd": "cargo test --lib", "args": {"command": "cargo test --lib"}}),
        json!({"type": "item", "role": "tool.output", "call_id": "sh-1", "output": "test result: ok", "exit_code": 0, "failed": false, "duration_ms": 120}),
        json!({"type": "item", "role": "agent.delegation", "call_id": "del-1", "name": "spawn", "text": "Run integration checks", "linked_session_id": "task-100-worker"}),
        json!({"type": "item", "role": "tool.output", "call_id": "del-1", "output": "worker spawned"}),
        json!({"type": "item", "role": "agent.commentary", "text": "", "evidence": "heuristic"}),
        json!({"type": "loop_end", "ts": "2026-12-14T10:00:10Z", "outcome": "completed", "usage": {"input": 500, "cached": 100, "output": 80}}),
    ];
    write_jsonl(&parent, &parent_initial);

    write_jsonl(
        &child,
        &[
            json!({
                "format": "trace-index/v1",
                "type": "session",
                "runtime": "custom-ide",
                "id": "task-100-worker",
                "ts": "2026-12-14T10:00:02Z",
                "name": "worker-1",
                "delegated_from": "task-100"
            }),
            json!({"type": "item", "role": "human.request", "ts": 1_765_706_402_100_i64, "text": "Run integration checks"}),
            json!({"type": "item", "role": "agent.final_answer", "ts": 1_765_706_404_000_i64, "text": "All integration checks passed"}),
        ],
    );

    (parent, parent_initial)
}

fn assert_parent_items(db_str: &str) {
    let items = run_json(&[
        "--db",
        db_str,
        "query",
        "run",
        "SELECT json_extract(i.semantic, '$.role') AS role,
                json_extract(i.semantic, '$.evidence_strength') AS strength,
                json_extract(i.semantic, '$.value.call_item_id') AS call_item_id,
                json_extract(i.semantic, '$.value.child_session_id') AS child_sid,
                json_extract(i.semantic, '$.value.shell_fragments[0].statements[0].invocations[0].program') AS shell_exe,
                json_extract(i.semantic, '$.value.text') AS text_ref
           FROM items i
           JOIN sessions s USING(session_id)
          WHERE s.native_id = 'task-100'
          ORDER BY i.item_id",
    ]);
    let item_rows = items["data"]["rows"].as_array().unwrap();
    let roles: Vec<&str> = item_rows
        .iter()
        .map(|r| r["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        vec![
            "runtime.context",
            "human.request",
            "agent.reasoning",
            "agent.tool_call.shell",
            "tool.output",
            "agent.delegation",
            "tool.output",
            "agent.commentary",
        ]
    );
    assert_eq!(item_rows[3]["shell_exe"], "cargo");
    assert!(item_rows[4]["call_item_id"].is_i64());
    assert!(item_rows[5]["child_sid"].is_i64());
    assert!(item_rows[6]["call_item_id"].is_i64());
    assert_eq!(item_rows[7]["strength"], "heuristic");
    assert!(item_rows[7]["text_ref"].is_null());
}

fn assert_search_status_and_metadata(db_str: &str, meta_str: &str) {
    let search = run_json(&[
        "--db",
        db_str,
        "query",
        "template",
        "run",
        "search-sessions",
        "-p",
        "runtime=custom-ide",
        "-p",
        "query=integration",
    ]);
    assert_eq!(search["data"]["returned"], 2);

    let worker_only = run_json(&[
        "--db",
        db_str,
        "query",
        "template",
        "run",
        "search-sessions",
        "-p",
        "runtime=custom-ide",
        "-p",
        "query=passed",
    ]);
    assert_eq!(worker_only["data"]["returned"], 1);
    assert_eq!(
        worker_only["data"]["rows"][0]["native_id"],
        "task-100-worker"
    );

    let status = run_json(&["--db", db_str, "index", "status"]);
    let observed = status["data"]["observed_roles"].as_array().unwrap();
    assert!(observed.iter().any(|entry| {
        entry["semantic_role"] == "agent.tool_call.shell"
            && entry["adapters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a == "custom-ide")
    }));

    let meta_set = run_json(&[
        "--metadata-db",
        meta_str,
        "session",
        "metadata",
        "set",
        "--runtime",
        "custom-ide",
        "--native-id",
        "task-100",
        "--json",
        "{\"tag\":\"verified\"}",
    ]);
    assert_eq!(meta_set["data"]["version"], 1);

    let verified = run_json(&["--db", db_str, "record", "verify", "--all"]);
    assert_eq!(verified["data"]["failed"], 0);
    assert_eq!(verified["data"]["verified"], verified["data"]["total"]);
}

#[test]
fn canonical_v1_end_to_end_sync_query_verify_metadata_and_append() {
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("index.sqlite");
    let meta_db = dir.path().join("metadata.sqlite");
    let traces = dir.path().join("traces");
    fs::create_dir_all(&traces).expect("create traces dir");
    let (parent, mut appended) = write_fixture_pair(&traces);

    let db_str = db.to_str().unwrap();
    let meta_str = meta_db.to_str().unwrap();
    let traces_str = traces.to_str().unwrap();

    let sync = run_json(&["--db", db_str, "index", "sync", traces_str]);
    assert_eq!(sync["data"]["indexed_files"], 2);
    assert_eq!(sync["data"]["failed_files"], 0);

    let sessions = run_json(&[
        "--db",
        db_str,
        "query",
        "run",
        "SELECT s.runtime, s.native_id, s.name, s.working_directory,
                (SELECT src.runtime FROM sources src WHERE src.source_id = json_extract(s.source_ids, '$[0]')) AS src_runtime,
                json_extract(s.delegated_from, '$.session_id') AS delegated_parent_sid
           FROM sessions s
          ORDER BY s.native_id",
    ]);
    let rows = sessions["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["runtime"], "custom-ide");
    assert_eq!(rows[0]["src_runtime"], "custom-ide");
    assert_eq!(rows[0]["name"], "Refactor login flow");
    assert!(rows[1]["delegated_parent_sid"].is_i64());

    assert_parent_items(db_str);
    assert_search_status_and_metadata(db_str, meta_str);

    appended.push(json!({"type": "loop_start", "id": "turn-2", "ts": "2026-12-14T10:01:00Z"}));
    appended.push(json!({"type": "item", "role": "human.request", "ts": 1_765_706_460_100_i64, "text": "Summarize changes"}));
    appended.push(json!({"type": "item", "role": "agent.final_answer", "ts": 1_765_706_462_000_i64, "text": "Done summarizing"}));
    appended
        .push(json!({"type": "loop_end", "ts": "2026-12-14T10:01:02Z", "outcome": "completed"}));
    write_jsonl(&parent, &appended);

    let resync = run_json(&["--db", db_str, "index", "sync", traces_str]);
    assert_eq!(resync["data"]["indexed_files"], 1);
    assert_eq!(resync["data"]["unchanged_files"], 1);
    assert_eq!(resync["data"]["failed_files"], 0);

    let loops = run_json(&[
        "--db",
        db_str,
        "query",
        "run",
        "SELECT l.native_id, json_extract(l.end, '$.outcome') AS outcome
           FROM loops l
           JOIN sessions s USING(session_id)
          WHERE s.native_id = 'task-100'
          ORDER BY l.session_position",
    ]);
    let loop_rows = loops["data"]["rows"].as_array().unwrap();
    assert_eq!(loop_rows.len(), 2);
    assert_eq!(loop_rows[1]["native_id"], "turn-2");
    assert_eq!(loop_rows[1]["outcome"], "completed");

    let caps = run_json(&["schema", "capabilities"]);
    let features = caps["data"]["capabilities"]["features"].as_array().unwrap();
    assert!(features.iter().any(|f| f == "canonical-trace-v1"));
}

#[test]
fn canonical_v1_rejects_invalid_runtime_slug_without_publishing_session() {
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("index.sqlite");
    let bad = dir.path().join("bad.jsonl");
    write_jsonl(
        &bad,
        &[
            json!({
                "format": "trace-index/v1",
                "type": "session",
                "runtime": "InvalidCaps",
                "id": "s1"
            }),
            json!({"type": "item", "role": "human.request", "text": "hello"}),
        ],
    );

    let sync = run_json(&[
        "--db",
        db.to_str().unwrap(),
        "index",
        "sync",
        bad.to_str().unwrap(),
    ]);
    assert_eq!(sync["data"]["indexed_files"], 0);
    assert_eq!(sync["data"]["skipped_files"], 1);
    assert_eq!(sync["data"]["failed_files"], 0);
}
