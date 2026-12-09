//! Native source selection and evidence through the compiled CLI.
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

const HASH: &str = "0123456789abcdef0123456789abcdef";
const UUID: &str = "12345678-1234-4321-abcd-1234567890ab";

struct Index {
    tmp: tempfile::TempDir,
    session: PathBuf,
}

impl Index {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("sessions").join(HASH).join(UUID);
        fs::create_dir_all(&session).unwrap();
        fs::write(tmp.path().join("config.toml"), "schema_version = 1\n").unwrap();
        Self { tmp, session }
    }

    fn run(&self, args: &[&str]) -> Value {
        let root = self.tmp.path();
        let out = Command::new(env!("CARGO_BIN_EXE_trace-index"))
            .env("TRACE_INDEX_NO_UPDATE_CHECK", "1")
            .arg("--config")
            .arg(root.join("config.toml"))
            .arg("--metadata-db")
            .arg(root.join("metadata.sqlite"))
            .arg("--db")
            .arg(root.join("index.sqlite"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].clone()
    }

    fn sync(&self, path: &Path) -> Value {
        self.run(&["index", "sync", path.to_str().unwrap()])
    }
    fn query(&self, sql: &str) -> Value {
        self.run(&["query", "run", sql])["rows"].clone()
    }
}

fn header() -> Value {
    json!({"type":"metadata","protocol_version":"1.10"})
}

fn event(kind: &str, payload: &Value) -> Value {
    json!({"timestamp":1234.125,"message":{"type":kind,"payload":payload}})
}

fn append(path: &Path, records: &[Value]) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    for v in records {
        writeln!(file, "{v}").unwrap();
    }
}

#[test]
fn selects_one_source_and_promotes_only_a_confirmed_wire() {
    let index = Index::new();
    let context = index.session.join("context.jsonl");
    let wire = index.session.join("wire.jsonl");
    let prompt = json!({"role":"_system_prompt","content":"fixture instructions"});
    append(
        &context,
        &[
            prompt.clone(),
            json!({"role":"user","content":"contextonly"}),
        ],
    );
    append(&index.session.join("context_1.jsonl"), &[prompt]);
    fs::write(index.session.join("state.json"), "{}").unwrap();
    append(&wire, &[header()]);
    let report = index.sync(&index.session);
    assert_eq!(report["discovered_files"], 1);
    assert_eq!(report["indexed_items"], 2);
    assert_eq!(index.sync(&wire)["skipped_files"], 1);
    fs::write(&wire, "broken\n{}\n").unwrap();
    assert_eq!(index.sync(&index.session)["skipped_files"], 1);
    assert_eq!(
        index.query("SELECT count(*) AS n FROM item_search(search_query('contextonly'))"),
        json!([{"n":1}])
    );

    fs::write(&wire, "").unwrap();
    append(
        &wire,
        &[
            header(),
            event("TurnBegin", &json!({"user_input":"wireonly"})),
            event("TurnEnd", &json!({})),
        ],
    );
    let child = index.session.join("subagents/worker");
    fs::create_dir_all(&child).unwrap();
    append(
        &child.join("wire.jsonl"),
        &[
            header(),
            event("TurnBegin", &json!({"user_input":"childtask"})),
        ],
    );
    append(
        &wire,
        &[event(
            "SubagentEvent",
            &json!({"agent_id":"worker","event":{"type":"TurnBegin","payload":{"user_input":"childtask"}}}),
        )],
    );
    let promoted = index.sync(&index.session);
    assert_eq!(promoted["indexed_files"], 2);
    assert_eq!(promoted["failed_files"], 0);
    assert_eq!(index.sync(&context)["skipped_files"], 1);
    assert_eq!(
        index.query("SELECT count(*) AS n FROM sources"),
        json!([{"n":2}])
    );
    assert_eq!(
        index.query("SELECT count(*) AS n FROM item_search(search_query('contextonly'))"),
        json!([{"n":0}])
    );
    assert_eq!(
        index.query("SELECT count(*) AS n FROM item_search(search_query('childtask'))"),
        json!([{"n":1}])
    );
    assert_eq!(index.query("SELECT child.native_id AS child, parent.native_id AS parent FROM sessions child JOIN sessions parent ON parent.session_id=json_extract(child.delegated_from,'$.session_id')"),json!([{"child":format!("{UUID}/subagents/worker"),"parent":UUID}]));
    assert_eq!(
        index.query("SELECT count(*) AS n FROM loops"),
        json!([{"n":2}])
    );
    assert_eq!(index.sync(&index.session)["unchanged_files"], 2);
}

#[test]
fn split_arguments_partial_tail_and_rewrite_keep_verifiable_semantics() {
    let index = Index::new();
    let wire = index.session.join("wire.jsonl");
    append(
        &wire,
        &[
            header(),
            event("TurnBegin", &json!({"user_input":"start"})),
            event("StepBegin", &json!({"n":1})),
            event("ContentPart", &json!({"type":"think","think":"plan"})),
            event("ContentPart", &json!({"type":"text","text":"intermediate"})),
            event(
                "ToolCall",
                &json!({"id":"first","function":{"name":"ReadFile","arguments":"{}"}}),
            ),
            event(
                "ToolCall",
                &json!({"id":"second","function":{"name":"Shell","arguments":"{\"command\":"}}),
            ),
        ],
    );
    assert_eq!(index.sync(&wire)["indexed_files"], 1);
    append(
        &wire,
        &[
            event(
                "ToolResult",
                &json!({"tool_call_id":"first","return_value":{"output":"earlier","is_error":false}}),
            ),
            event("ToolCallPart", &json!({"arguments_part":"\"printf hi"})),
            event("ToolCallPart", &json!({"arguments_part":" | cat\"}"})),
            event(
                "ToolResult",
                &json!({"tool_call_id":"second","return_value":{"output":"hi","is_error":false}}),
            ),
            event(
                "StatusUpdate",
                &json!({"token_usage":{"input_other":3,"input_cache_read":4,"input_cache_creation":1,"output":2}}),
            ),
            event("SteerInput", &json!({"user_input":"continue"})),
            event("StepBegin", &json!({"n":2})),
            event("ContentPart", &json!({"type":"text","text":"finished"})),
            event(
                "StatusUpdate",
                &json!({"token_usage":{"input_other":1,"input_cache_read":1,"input_cache_creation":0,"output":1}}),
            ),
        ],
    );
    let end = event("TurnEnd", &json!({})).to_string();
    let mut writer = fs::OpenOptions::new().append(true).open(&wire).unwrap();
    write!(writer, "{end}").unwrap();
    let appended = index.sync(&wire);
    assert_eq!(appended["incomplete_files"], 1);
    assert_eq!(index.query("SELECT count(*) AS n FROM items WHERE json_extract(semantic,'$.role')='agent.final_answer'"),json!([{"n":0}]));
    writeln!(writer).unwrap();
    writeln!(writer, "not json").unwrap();
    let complete = index.sync(&wire);
    assert_eq!(complete["malformed_records"], 1);
    let sql = "SELECT json_extract(semantic,'$.role') AS role,json_extract(semantic,'$.value.arguments.command') AS cmd,json_array_length(record_ids) AS witnesses,occurred_at FROM items WHERE json_extract(semantic,'$.value.tool_name')='Shell'";
    let shell = index.query(sql);
    assert_eq!(
        shell,
        json!([{"role":"agent.tool_call.shell","cmd":"printf hi | cat","witnesses":3,"occurred_at":1_234_125}])
    );
    let ids = index.query("SELECT j.value AS id FROM items i, json_each(i.record_ids) j WHERE json_extract(i.semantic,'$.role')='agent.tool_call.shell'");
    for row in ids.as_array().unwrap() {
        assert_eq!(
            index.run(&["record", "verify", &row["id"].to_string()])["status"],
            "verified"
        );
    }
    assert_eq!(index.query("SELECT count(*) AS n FROM items o JOIN items c ON c.item_id=json_extract(o.semantic,'$.value.call_item_id') WHERE json_extract(o.semantic,'$.role')='tool.output'"),json!([{"n":2}]));
    assert_eq!(index.query("SELECT count(*) AS n FROM items WHERE json_extract(semantic,'$.role')='agent.final_answer' AND json_extract(semantic,'$.evidence_strength')='heuristic' AND json_array_length(record_ids)=2"),json!([{"n":1}]));
    assert_eq!(index.query("SELECT json_extract(usage,'$.input') AS input,json_extract(usage,'$.output') AS output,json_extract(end,'$.outcome') AS outcome FROM loops"),json!([{"input":10,"output":3,"outcome":null}]));
    let rebuild = index.run(&["index", "sync", "--rebuild", wire.to_str().unwrap()]);
    assert_eq!(rebuild["failed_files"], 0);
    assert_eq!(index.query(sql), shell);
    fs::write(&wire, "").unwrap();
    append(
        &wire,
        &[
            header(),
            event("TurnBegin", &json!({"user_input":"replacement"})),
            event("StepBegin", &json!({"n":1})),
            event("StepInterrupted", &json!({})),
        ],
    );
    assert_eq!(index.sync(&wire)["rebuilt_files"], 1);
    assert_eq!(
        index.query("SELECT end,usage FROM loops"),
        json!([{"end":null,"usage":null}])
    );
    assert_eq!(
        index.query("SELECT count(*) AS n FROM item_search(search_query('finished'))"),
        json!([{"n":0}])
    );
}

#[test]
fn overflow_keeps_fragment_witnesses_and_missing_step_counts_stay_absent() {
    let index = Index::new();
    fs::write(
        index.tmp.path().join("config.toml"),
        "schema_version = 1\n[indexing]\nmax_published_text_bytes = 8\n",
    )
    .unwrap();
    let wire = index.session.join("wire.jsonl");
    append(
        &wire,
        &[
            header(),
            event("TurnBegin", &json!({"user_input":"one"})),
            event("StepBegin", &json!({"n":1})),
            event(
                "ToolCall",
                &json!({"id":"t","function":{"name":"Shell","arguments":"{"}}),
            ),
            event("ToolCallPart", &json!({"arguments_part":"\"command\":"})),
            event("ToolCallPart", &json!({"arguments_part":"\"pwd\"}"})),
            event(
                "ToolResult",
                &json!({"tool_call_id":"t","return_value":{"is_error":true,"message":"Execution refused","output":""}}),
            ),
            event(
                "StatusUpdate",
                &json!({"token_usage":{"input_other":3,"output":2,"input_cache_read":0,"input_cache_creation":0}}),
            ),
            event("StepBegin", &json!({"n":2})),
            event("TurnEnd", &json!({})),
        ],
    );
    assert_eq!(index.sync(&wire)["indexed_files"], 1);
    assert_eq!(index.query("SELECT json_extract(semantic,'$.value.arguments') AS args,json_array_length(record_ids) AS witnesses FROM items WHERE json_extract(semantic,'$.role')='agent.tool_call'"),json!([{"args":null,"witnesses":3}]));
    assert_eq!(index.query("SELECT json_extract(semantic,'$.value.failed') AS failed,json_extract(semantic,'$.value.exit_code') AS code FROM items WHERE json_extract(semantic,'$.role')='tool.output'"),json!([{"failed":1,"code":null}]));
    assert_eq!(
        index.query("SELECT usage FROM loops"),
        json!([{"usage":null}])
    );
}
