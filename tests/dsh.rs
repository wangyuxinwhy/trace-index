//! DSH v4 contract exercised through the compiled CLI and public SQL surface.
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    dir: TempDir,
    source: PathBuf,
}
impl Fixture {
    fn new(compressed: bool) -> Self {
        let dir = TempDir::new().unwrap();
        let session = dir.path().join("sessions/workspace/session-example");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("session.lock"), "locked").unwrap();
        fs::write(dir.path().join("config.toml"), "schema_version = 1\n").unwrap();
        let source = session.join(if compressed {
            "session.v4.jsonl.zstd"
        } else {
            "session.v4.jsonl"
        });
        Self { dir, source }
    }
    fn root(&self) -> &Path {
        self.dir.path()
    }
    fn invoke(&self, args: &[&str], success: bool) -> Value {
        let out = Command::new(env!("CARGO_BIN_EXE_trace-index"))
            .arg("--config")
            .arg(self.root().join("config.toml"))
            .arg("--db")
            .arg(self.root().join("index.sqlite"))
            .arg("--metadata-db")
            .arg(self.root().join("metadata.sqlite"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            success,
            "args={args:?}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].clone()
    }
    fn command(&self, args: &[&str]) -> Value {
        self.invoke(args, true)
    }
    fn sync(&self) -> Value {
        self.command(&[
            "index",
            "sync",
            "--include-sources",
            self.source.to_str().unwrap(),
        ])
    }
    fn query(&self, sql: &str) -> Value {
        self.command(&["query", "run", sql])["rows"].clone()
    }
    fn write(&self, text: &str) {
        let bytes = if self.source.extension().unwrap() == "zstd" {
            zstd::stream::encode_all(text.as_bytes(), 1).unwrap()
        } else {
            text.as_bytes().to_vec()
        };
        fs::write(&self.source, bytes).unwrap();
    }
    fn template(&self, name: &str, params: &[&str]) -> Value {
        let mut args = vec!["query", "template", "run", name];
        for p in params {
            args.extend(["-p", *p]);
        }
        self.command(&args)["rows"].clone()
    }
}
fn header() -> String {
    format!(
        "{}\n",
        json!({"type":"session","version":4,"id":"session-example","cwd":"/workspace","createdAt":1000})
    )
}
#[allow(clippy::needless_pass_by_value)]
fn event(kind: &str, data: Value) -> String {
    format!(
        "{}\n",
        json!({"type":kind,"seq":9000,"time":2000,"data":data})
    )
}
fn user(text: &str) -> String {
    event(
        "user/message",
        json!({"source":{"kind":"user"},"content":[{"type":"text","text":text}]}),
    )
}
fn trace() -> String {
    [header(),event("turn/start",json!({"turn":1})),
     event("system/message",json!({"turn":1,"message":{"role":"system","content":[{"type":"text","text":"system-only sentinel"}]}})),
     user("find the widget"),
     event("assistant/message",json!({"turn":1,"step":1,"message":{"source":{"kind":"model","model":"dsh-test-model"},"content":[{"type":"reasoning","text":"inspect widget"},{"type":"text","text":"checking widget"},{"type":"tool-call","id":"call-a","name":"bash","arguments":"{}"}]},"usage":{"inputTokens":10,"outputTokens":4,"cacheReadTokens":20,"cacheWriteTokens":2,"reasoningTokens":1},"stream":[{"chunk":{"type":"finish","reason":{"kind":"tool-calls"}}}]})),
     event("tool/call",json!({"turn":1,"step":1,"callId":"call-a","name":"bash","arguments":"{\"command\":\"printf widget | cat; false\",\"workdir\":\"/workspace\"}"})),
     event("tool/result",json!({"turn":1,"step":1,"message":{"toolCallId":"call-a","source":{"kind":"tool","callId":"call-a"},"isError":false,"content":[{"type":"text","text":"widget\n[exit code: 1]"}]}})),
     user("also check details"),
     event("compaction/summary",json!({"compactionId":"c1","summary":[{"type":"text","text":"summary of widget"}]})),
     event("assistant/message",json!({"turn":1,"step":2,"message":{"source":{"kind":"model","model":"dsh-test-model"},"content":[{"type":"text","text":"widget details"}]},"usage":{"inputTokens":5,"outputTokens":2,"totalTokens":7},"stream":[{"chunk":{"type":"finish","reason":{"kind":"stop"}}}]})),
     event("turn/end",json!({"turn":1,"reason":{"kind":"completed"}})),
     event("session/title",json!({"title":"Widget review"}))].concat()
}

#[test]
fn l1_discovery_plain_and_zstd_physical_ranges_and_idempotency() {
    for compressed in [false, true] {
        let f = Fixture::new(compressed);
        let text = trace();
        f.write(&text);
        let indexed = f.command(&[
            "index",
            "sync",
            "--include-sources",
            f.source.parent().unwrap().to_str().unwrap(),
        ]);
        assert_eq!(indexed["discovered_files"], 1);
        assert_eq!(indexed["indexed_records"], 12);
        assert_eq!(
            f.query("SELECT runtime,native_id,working_directory,created_at,name FROM sessions"),
            json!([{"runtime":"dsh","native_id":"session-example","working_directory":"/workspace","created_at":1000,"name":"Widget review"}])
        );
        let records = f.query(
            "SELECT record_id,source_position,content_range FROM records ORDER BY source_position",
        );
        let mut offset = 0;
        for (row, line) in records
            .as_array()
            .unwrap()
            .iter()
            .zip(text.split_inclusive('\n'))
        {
            let range: Value =
                serde_json::from_str(row["content_range"].as_str().unwrap()).unwrap();
            assert_eq!(range["start"], offset);
            assert_eq!(range["end"], offset + line.len() - 1);
            offset += line.len();
            let id = row["record_id"].to_string();
            assert_eq!(f.command(&["record", "verify", &id])["status"], "verified");
        }
        assert_eq!(records.as_array().unwrap().len(), 12);
        assert_eq!(f.sync()["unchanged_files"], 1);
    }
}

#[test]
fn l2_semantics_and_l3_blobs_and_evidence_are_source_backed() {
    let f = Fixture::new(true);
    let text = trace();
    f.write(&text);
    f.sync();
    let roles =
        f.query("SELECT json_extract(semantic,'$.role') AS role FROM items ORDER BY item_id");
    assert_eq!(
        roles,
        json!([{"role":"runtime.instructions"},{"role":"human.request"},{"role":"agent.reasoning"},{"role":"agent.commentary"},{"role":"agent.tool_call.shell"},{"role":"tool.output"},{"role":"human.steering"},{"role":"runtime.compaction_summary"},{"role":"agent.final_answer"}])
    );
    let loops = f.query("SELECT native_id,json_extract(end,'$.outcome') AS outcome,json_extract(model,'$.id') AS model,usage FROM loops");
    assert_eq!(loops[0]["native_id"], "1");
    assert_eq!(loops[0]["outcome"], "completed");
    assert_eq!(loops[0]["model"], "dsh-test-model");
    let usage: Value = serde_json::from_str(loops[0]["usage"].as_str().unwrap()).unwrap();
    assert_eq!(usage, json!({"input":37,"output":6}));
    let linked = f.query("SELECT json_extract(o.semantic,'$.value.call_item_id')=c.item_id AS paired,json_extract(o.semantic,'$.value.exit_code') AS exit_code,json_extract(o.semantic,'$.value.failed') AS failed FROM items o,items c WHERE json_extract(o.semantic,'$.role')='tool.output' AND json_extract(c.semantic,'$.role')='agent.tool_call.shell'");
    assert_eq!(linked, json!([{"paired":1,"exit_code":1,"failed":1}]));
    let blobs = f.query("SELECT i.record_ids,b.text,b.full_bytes,json_extract(i.semantic,'$.evidence_strength') AS strength FROM items i JOIN blobs b ON b.blob_id=json_extract(i.semantic,'$.value.text.blob_id') WHERE json_extract(i.semantic,'$.role')='agent.final_answer'");
    assert_eq!(blobs[0]["text"], "widget details");
    assert_eq!(blobs[0]["full_bytes"], 14);
    assert_eq!(blobs[0]["strength"], "structural");
    let ids: Vec<i64> = serde_json::from_str(blobs[0]["record_ids"].as_str().unwrap()).unwrap();
    let id = ids[0].to_string();
    assert_eq!(f.command(&["record", "inspect", &id])["raw_verified"], true);
    let output = f.root().join("record.json");
    f.command(&[
        "record",
        "export",
        &id,
        "--output",
        output.to_str().unwrap(),
    ]);
    assert_eq!(
        fs::read_to_string(output).unwrap(),
        text.lines().nth(9).unwrap()
    );
    let system_hits = f.query("SELECT count(*) AS n FROM item_search(search_query('sentinel'))");
    assert_eq!(system_hits, json!([{"n":0}]));
}

#[test]
fn l4_builtin_templates_accept_dsh_and_find_shell_structure() {
    let f = Fixture::new(true);
    f.write(&trace());
    f.sync();
    let shell = f.template(
        "shell-calls",
        &[
            "runtime=dsh",
            "session=dsh:session-example",
            "program=cat",
            "failed_only=true",
        ],
    );
    assert_eq!(shell.as_array().unwrap().len(), 1);
    assert_eq!(shell[0]["exit_code"], 1);
    assert!(
        shell[0]["command"]
            .as_str()
            .unwrap()
            .contains("printf widget | cat")
    );
    let transcript = f.template(
        "session-transcript",
        &["session=dsh:session-example", "include_provenance=true"],
    );
    assert_eq!(transcript.as_array().unwrap().len(), 4);
    assert_eq!(transcript[0]["role"], "human.request");
    assert_eq!(transcript[3]["role"], "agent.final_answer");
    let item = transcript[0]["item_id"].to_string();
    let parameter = format!("item_id={item}");
    let context = f.template("item-context", &[&parameter]);
    assert!(!context.as_array().unwrap().is_empty());
    let recent = f.template("recent-sessions", &["runtime=dsh"]);
    assert_eq!(recent.as_array().unwrap().len(), 1);
    let hits = f.template("search-items", &["query=widget", "runtime=dsh"]);
    assert!(!hits.as_array().unwrap().is_empty());
    let sessions = f.template("search-sessions", &["query=widget", "runtime=dsh"]);
    assert_eq!(sessions.as_array().unwrap().len(), 1);
}

#[test]
fn l1_partial_tail_indexes_complete_prefix_and_completes_on_append() {
    for compressed in [false, true] {
        let f = Fixture::new(compressed);
        let initial = header() + &event("turn/start", json!({"turn":1})) + &user("prefix");
        let tail = user("appended");
        let half = &tail[..tail.len() / 2];

        // Trailing partial line stays outside the indexed prefix cleanly.
        f.write(&(initial.clone() + half));
        let partial = f.sync();
        assert_eq!(partial["failed_files"], 0);
        assert_eq!(partial["incomplete_files"], 1);
        assert_eq!(partial["indexed_records"], 3);

        // Once the line completes, incremental append indexes only the new record.
        f.write(&(initial.clone() + &tail));
        let completed = f.sync();
        assert_eq!(completed["failed_files"], 0);
        assert_eq!(completed["incomplete_files"], 0);
        assert_eq!(completed["indexed_records"], 1);
        assert_eq!(
            f.query("SELECT count(*) AS n FROM records"),
            json!([{"n":4}])
        );
        assert_eq!(f.command(&["record", "verify", "3"])["status"], "verified");
        assert_eq!(f.sync()["unchanged_files"], 1);

        // A rewritten source rebuilds cleanly in place like other Runtimes.
        f.write(&initial.replace("prefix", "edited"));
        let rebuilt = f.sync();
        assert_eq!(rebuilt["rebuilt_files"], 1);
        assert_eq!(
            f.query("SELECT b.text FROM items i JOIN blobs b ON b.blob_id=json_extract(i.semantic,'$.value.text.blob_id') WHERE json_extract(i.semantic,'$.role')='human.request'"),
            json!([{"text":"edited"}])
        );
    }
}

#[test]
fn l1_corrupt_zstd_and_concatenated_frames_are_atomic() {
    let f = Fixture::new(true);
    let initial = header() + &event("turn/start", json!({"turn":1})) + &user("prefix");
    f.write(&initial);
    f.sync();
    let before = f.query("SELECT * FROM records ORDER BY record_id");
    let good = fs::read(&f.source).unwrap();
    for bytes in [
        good[..good.len() - 3].to_vec(),
        [good.clone(), b"corrupt frame".to_vec()].concat(),
    ] {
        fs::write(&f.source, bytes).unwrap();
        assert_eq!(
            f.invoke(&["index", "sync", f.source.to_str().unwrap()], false)["failed_files"],
            1
        );
        assert_eq!(f.query("SELECT * FROM records ORDER BY record_id"), before);
    }
    f.write(&initial);
    let extra = event("turn/end", json!({"turn":1,"reason":{"kind":"completed"}}));
    fs::OpenOptions::new()
        .append(true)
        .open(&f.source)
        .unwrap()
        .write_all(&zstd::stream::encode_all(extra.as_bytes(), 1).unwrap())
        .unwrap();
    assert_eq!(f.sync()["indexed_records"], 1);
    assert_eq!(
        f.query("SELECT count(*) AS n FROM records"),
        json!([{"n":4}])
    );
}

#[test]
fn l1_encoding_rotation_preserves_ids_and_rejects_mismatched_sibling_without_rebuild() {
    let mut f = Fixture::new(false);
    let text = trace();
    f.write(&text);
    f.sync();
    let before = f.query("SELECT record_id FROM records ORDER BY record_id");
    let source_id = f.query("SELECT source_id FROM sources");
    let plain = f.source.clone();
    f.source = plain.with_extension("jsonl.zstd");
    f.write(&text);
    assert_eq!(
        f.command(&["index", "sync", plain.parent().unwrap().to_str().unwrap()])["discovered_files"],
        1
    );
    fs::remove_file(&plain).unwrap();
    assert_eq!(f.sync()["unchanged_files"], 1);
    assert_eq!(f.query("SELECT source_id FROM sources"), source_id);
    assert_eq!(
        f.query("SELECT record_id FROM records ORDER BY record_id"),
        before
    );
    assert_eq!(f.command(&["record", "verify", "1"])["status"], "verified");

    // Switching back to a plain sibling with a divergent prefix is skipped unless --rebuild is passed.
    fs::remove_file(&f.source).unwrap();
    f.source = plain;
    f.write(&(header() + &user("divergent")));
    let skipped = f.sync();
    assert_eq!(skipped["skipped_files"], 1);
    assert_eq!(
        f.query("SELECT record_id FROM records ORDER BY record_id"),
        before
    );
}

#[test]
fn empty_reasoning_no_cwd_compaction_pairing_and_subagent_links_persist_end_to_end() {
    let f = Fixture::new(true);
    let sessions_root = f.root().join("sessions");

    // 1. Parent session with empty reasoning, failed attempt without usage,
    //    compaction/summary + compact-checkpoint pairing, and subagent delegation/report.
    let parent_text = [
        header(),
        event(
            "request/header",
            json!({"header":{"config":{"provider":"deepseek","model":"deepseek-flash","reasoningEffort":"high"}}}),
        ),
        event(
            "request/context",
            json!({"provider":"deepseek","model":"deepseek-flash","contextWindow":128_000}),
        ),
        event("turn/start", json!({"turn":1})),
        user("delegate and answer"),
        event(
            "assistant/attempt",
            json!({"turn":1,"step":1,"stream":[{"chunk":{"type":"finish","reason":{"kind":"error"}}}]}),
        ),
        event(
            "assistant/message",
            json!({"turn":1,"step":1,"message":{"source":{"kind":"model","model":"deepseek-flash"},"content":[{"type":"reasoning","text":""},{"type":"text","text":"spawning child"}]},"usage":{"inputTokens":10,"outputTokens":5,"cacheReadTokens":0,"cacheWriteTokens":0,"totalTokens":15},"stream":[{"chunk":{"type":"finish","reason":{"kind":"tool-calls"}}}]}),
        ),
        event(
            "tool/call",
            json!({"turn":1,"step":1,"callId":"spawn-1","name":"spawn_teammate","arguments":"{\"name\":\"worker\",\"description\":\"Inspect module\",\"prompt\":\"Check module\"}"}),
        ),
        event(
            "team/member",
            json!({"version":2,"teamId":"session-example","member":{"id":"child-session-1","name":"worker","phase":"provisioning"}}),
        ),
        event(
            "tool/result",
            json!({"turn":1,"step":1,"message":{"toolCallId":"spawn-1","isError":false,"content":[{"type":"text","text":"{\"member\":{\"name\":\"worker\"}}"}]}}),
        ),
        event(
            "user/message",
            json!({"source":{"kind":"subagent-settled","form":"notice","summary":"worker done","senderSessionId":"child-session-1"},"content":[{"type":"text","text":"module ok"}]}),
        ),
        event(
            "compaction/summary",
            json!({"compactionId":"cmp-1","summary":[{"type":"text","text":"compact summary"}]}),
        ),
        event(
            "user/message",
            json!({"source":{"kind":"compact-checkpoint","compactionId":"cmp-1"},"content":[{"type":"text","text":"compact summary"}]}),
        ),
        event("turn/end", json!({"turn":1,"reason":{"kind":"completed"}})),
    ]
    .concat();
    f.write(&parent_text);

    // 2. Child subagent session with `parentSession`, `origin: "subagent"`, and omitted `cwd`.
    let child_dir = sessions_root.join("_no-cwd/child-session-1");
    fs::create_dir_all(&child_dir).unwrap();
    let child_text = [
        format!(
            "{}\n",
            json!({"type":"session","version":4,"id":"child-session-1","createdAt":1500,"parentSession":"session-example","isSeeded":false,"origin":"subagent"})
        ),
        event("turn/start", json!({"turn":1})),
        event(
            "assistant/message",
            json!({"turn":1,"step":1,"message":{"source":{"kind":"model","model":"deepseek-flash"},"content":[{"type":"reasoning","text":""},{"type":"text","text":"child done"}]},"stream":[{"chunk":{"type":"finish","reason":{"kind":"stop"}}}]}),
        ),
        event("turn/end", json!({"turn":1,"reason":{"kind":"completed"}})),
    ]
    .concat();
    fs::write(
        child_dir.join("session.v4.jsonl.zstd"),
        zstd::stream::encode_all(child_text.as_bytes(), 1).unwrap(),
    )
    .unwrap();

    let report = f.command(&["index", "sync", sessions_root.to_str().unwrap()]);
    assert_eq!(report["discovered_files"], 2);
    assert_eq!(report["indexed_files"], 2);
    assert_eq!(report["failed_files"], 0);

    // Verify empty reasoning became Unavailable with no text blob.
    let reasoning = f.query("SELECT json_extract(semantic,'$.value.representation') AS rep, json_extract(semantic,'$.value.text') AS text FROM items WHERE json_extract(semantic,'$.role')='agent.reasoning'");
    assert_eq!(
        reasoning,
        json!([{"rep":"unavailable","text":null},{"rep":"unavailable","text":null}])
    );

    // Verify model effort + context_window + committed usage survived failed attempt.
    let parent_loop = f.query("SELECT json_extract(model,'$.id') AS id, json_extract(model,'$.effort') AS effort, json_extract(model,'$.context_window') AS cw, json_extract(usage,'$.input') AS input FROM loops l JOIN sessions s ON s.session_id=l.session_id WHERE s.native_id='session-example'");
    assert_eq!(
        parent_loop,
        json!([{"id":"deepseek-flash","effort":"high","cw":128_000,"input":10}])
    );

    // Verify child session omitted cwd and linked delegated_from -> parent session_id.
    let child_lineage = f.query("SELECT c.working_directory, json_extract(c.delegated_from,'$.session_id') = p.session_id AS linked FROM sessions c JOIN sessions p ON p.native_id='session-example' WHERE c.native_id='child-session-1'");
    assert_eq!(
        child_lineage,
        json!([{"working_directory":null,"linked":1}])
    );

    // Verify delegation and subagent report resolved child_session_id / source_session_id.
    let delegation_link = f.query("SELECT json_extract(i.semantic,'$.value.child_session_id') = c.session_id AS linked FROM items i JOIN sessions c ON c.native_id='child-session-1' WHERE json_extract(i.semantic,'$.role')='agent.delegation'");
    assert_eq!(delegation_link, json!([{"linked":1}]));

    let report_link = f.query("SELECT json_extract(i.semantic,'$.value.source_session_id') = c.session_id AS linked FROM items i JOIN sessions c ON c.native_id='child-session-1' WHERE json_extract(i.semantic,'$.role')='subagent.report'");
    assert_eq!(report_link, json!([{"linked":1}]));

    // Verify compaction deduplication: ONE runtime.compaction_summary citing BOTH records.
    let compaction = f.query("SELECT json_array_length(record_ids) AS witnesses FROM items WHERE json_extract(semantic,'$.role')='runtime.compaction_summary'");
    assert_eq!(compaction, json!([{"witnesses":2}]));
}

#[test]
fn complete_malformed_and_unknown_records_remain_verifiable_physical_evidence() {
    let f = Fixture::new(true);
    let text = header()
        + "invalid json\n"
        + &event(
            "extension/unknown",
            json!({"role":"user","text":"not a human"}),
        );
    f.write(&text);
    let result = f.sync();
    assert_eq!(result["indexed_records"], 3);
    assert_eq!(result["malformed_records"], 1);
    assert_eq!(f.query("SELECT count(*) AS n FROM items"), json!([{"n":0}]));
    for id in ["1", "2", "3"] {
        assert_eq!(f.command(&["record", "verify", id])["status"], "verified");
    }
}

#[test]
fn explicit_rebuild_authorizes_replacement_and_new_valid_sources_use_pipeline() {
    let f = Fixture::new(true);
    f.write(&(header() + &user("old")));
    f.sync();
    f.write(&(header() + &user("replacement")));
    f.command(&["index", "sync", "--rebuild", f.source.to_str().unwrap()]);
    assert_eq!(f.query("SELECT b.text FROM items i JOIN blobs b ON b.blob_id=json_extract(i.semantic,'$.value.text.blob_id') WHERE json_extract(i.semantic,'$.role')='human.request'"),json!([{"text":"replacement"}]));
    let root = f.root().join("batch");
    fs::create_dir(&root).unwrap();
    for n in 0..5 {
        let text = (header() + &user("batch")).replace("session-example", &format!("batch-{n}"));
        fs::write(
            root.join(format!("{n}.jsonl.zstd")),
            zstd::stream::encode_all(text.as_bytes(), 1).unwrap(),
        )
        .unwrap();
    }
    assert_eq!(
        f.command(&["index", "sync", root.to_str().unwrap()])["indexed_records"],
        10
    );
    assert_eq!(
        f.query("SELECT count(*) AS n FROM sessions WHERE runtime='dsh'"),
        json!([{"n":6}])
    );
}

#[test]
fn oversized_records_stay_physical_and_absent_tool_status_stays_unknown() {
    let f = Fixture::new(true);
    let big = event("extension/large", json!({"text":"x".repeat(4096)}));
    f.write(&(header() + &big));
    let report = f.command(&[
        "index",
        "sync",
        "--max-record-bytes",
        "256",
        f.source.to_str().unwrap(),
    ]);
    assert_eq!(report["indexed_records"], 2);
    assert_eq!(report["oversized_records"], 1);
    assert_eq!(f.command(&["record", "verify", "2"])["status"], "verified");
    assert_eq!(f.query("SELECT count(*) AS n FROM items"), json!([{"n":0}]));
    let mut text = header();
    text += &event(
        "tool/call",
        json!({"callId":"unknown","name":"bash","arguments":"{\"command\":\"true\"}"}),
    );
    text += &event(
        "tool/result",
        json!({"message":{"toolCallId":"unknown","content":[{"type":"text","text":"no exit evidence"}]}}),
    );
    f.write(&text);
    f.command(&["index", "sync", "--rebuild", f.source.to_str().unwrap()]);
    assert_eq!(f.query("SELECT json_extract(semantic,'$.value.exit_code') AS exit_code,json_extract(semantic,'$.value.failed') AS failed FROM items WHERE json_extract(semantic,'$.role')='tool.output'"),json!([{"exit_code":null,"failed":null}]));
}
