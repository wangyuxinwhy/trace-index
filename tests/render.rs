use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

const SESSION_A: &str = "aaaaaaaa-1111-4222-8333-444444444444";
const SESSION_B: &str = "bbbbbbbb-1111-4222-8333-555555555555";

fn cmd(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trace-index"));
    command
        .arg("--db")
        .arg(root.join("index.sqlite"))
        .arg("--metadata-db")
        .arg(root.join("metadata.sqlite"));
    command
}

fn data(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "stderr:\n{}\nstdout:\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout),
    );
    serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"].clone()
}

fn step(step_index: u64, source: &str, kind: &str, payload: &Value) -> String {
    let mut obj = json!({
        "step_index": step_index,
        "source": source,
        "type": kind,
        "status": "DONE",
        "created_at": format!("2026-02-03T04:05:{:02}Z", step_index % 60),
    });
    obj.as_object_mut()
        .unwrap()
        .extend(payload.as_object().unwrap().clone());
    format!("{obj}\n")
}

fn seed_two_sessions(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let brain = root.join("brain");
    let logs_a = brain.join(SESSION_A).join(".system_generated/logs");
    let logs_b = brain.join(SESSION_B).join(".system_generated/logs");
    fs::create_dir_all(&logs_a).unwrap();
    fs::create_dir_all(&logs_b).unwrap();

    let trace_a = logs_a.join("transcript_full.jsonl");
    let trace_b = logs_b.join("transcript_full.jsonl");

    fs::write(
        &trace_a,
        format!(
            "{}{}{}",
            step(
                0,
                "USER_EXPLICIT",
                "USER_INPUT",
                &json!({"content": "Investigate checkout timeout"})
            ),
            step(
                1,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({
                    "model": "test-model",
                    "content": "Checking checkout query.",
                    "tool_calls": [
                        {"name": "run_command", "args": {"CommandLine": "grep -n timeout app.log", "Cwd": "/srv/app"}}
                    ]
                })
            ),
            step(
                2,
                "MODEL",
                "GENERIC",
                &json!({
                    "content": "Created At: 2026-02-03T04:05:02Z\nCommand exited with code 0.\n\nCommand output:\nline 1 ok\nERROR: timeout waiting for </script> pool\nline 3 done"
                })
            ),
        ),
    )
    .unwrap();

    fs::write(
        &trace_b,
        format!(
            "{}{}{}",
            step(
                0,
                "USER_EXPLICIT",
                "USER_INPUT",
                &json!({"content": "Worker inspect pool config"})
            ),
            step(
                1,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({
                    "model": "test-model",
                    "tool_calls": [
                        {"name": "run_command", "args": {"CommandLine": "cat pool.toml", "Cwd": "/srv/app"}}
                    ]
                })
            ),
            step(
                2,
                "MODEL",
                "GENERIC",
                &json!({
                    "status": "RUNNING",
                    "content": "Tool is running as a background task"
                })
            ),
        ),
    )
    .unwrap();

    let sync_out = data(
        &cmd(root)
            .args(["index", "sync"])
            .arg(&brain)
            .output()
            .unwrap(),
    );
    assert_eq!(sync_out["indexed_files"], 2);
    (trace_a, trace_b)
}

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "sequential end-to-end CLI workflow verifies check, render, overwrite, stream, scaffold, batch verify, and offline degradation on one fixture"
)]
fn renders_full_traceshow_report_checks_and_scaffolds_end_to_end() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    let (trace_a, _trace_b) = seed_two_sessions(root);

    let items = data(
        &cmd(root)
            .args([
                "query",
                "run",
                "SELECT item_id, session_id, json_extract(semantic, '$.role') AS role, record_ids
                   FROM items ORDER BY item_id",
            ])
            .output()
            .unwrap(),
    )["rows"]
        .clone();
    let call_item = items
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "agent.tool_call.shell")
        .unwrap();
    let call_id = call_item["item_id"].as_i64().unwrap();
    let session_a_id = call_item["session_id"].as_i64().unwrap();
    let output_item = items
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["role"] == "tool.output")
        .unwrap();
    let output_rec_ids: Vec<i64> =
        serde_json::from_str(output_item["record_ids"].as_str().unwrap()).unwrap();
    let output_rec_id = output_rec_ids[0];

    let report_mdx = root.join("report.mdx");
    let mdx_source = format!(
        r#"+++
title = "Checkout Timeout Postmortem"
subtitle = "Synthetic multi-session verification"
author = "tester"
timezone = "+08:00"
+++

# Overview

<Claim id="root" status="confirmed" title="Pool exhausted during peak load" items={{[{call_id}]}} records={{[{output_rec_id}]}}>
See <TraceRef id={{{call_id}}} /> and raw record <TraceRef record={{{output_rec_id}}} label="raw output" />.
</Claim>

## Investigation

<Fold title="Primary evidence" badge="Session {session_a_id}" open={{true}}>
<TraceItem id={{{call_id}}} label="Run log grep" match="ERROR" highlightLines="5" open />
<TraceRecord id={{{output_rec_id}}} pointer="/content" label="Raw command output" match="timeout" />
</Fold>

## Context and Summary

<TraceContext around={{{call_id}}} window={{2}} label="Surrounding steps" />

<TraceTable template="shell-calls" params="session={session_a_id}" label="All shell commands" />
"#
    );
    fs::write(&report_mdx, mdx_source).unwrap();

    // 1. --check passes with zero findings.
    let check = data(
        &cmd(root)
            .args(["render", "--check"])
            .arg(&report_mdx)
            .output()
            .unwrap(),
    );
    assert_eq!(check["valid"], true);
    assert_eq!(check["tables_cited"], 1);

    // 2. Render to HTML + sidecar manifest deterministically.
    let out_html = root.join("report.html");
    let out_manifest = root.join("report.manifest.json");
    let rendered = data(
        &cmd(root)
            .args(["render", "--no-timestamp", "-o"])
            .arg(&out_html)
            .arg("--manifest")
            .arg(&out_manifest)
            .arg(&report_mdx)
            .output()
            .unwrap(),
    );
    assert_eq!(rendered["tables_rendered"], 1);
    assert_eq!(rendered["verification"]["hash_mismatch"], 0);
    assert!(rendered["verification"]["verified"].as_u64().unwrap() >= 2);
    assert_eq!(
        rendered["verification"]["verified"],
        rendered["verification"]["total_cited"]
    );

    let html_text = fs::read_to_string(&out_html).unwrap();
    assert!(html_text.contains("Checkout Timeout Postmortem"));
    assert!(html_text.contains("ts-claim-confirmed"));
    assert!(html_text.contains("<mark class=\"ts-mark\">ERROR</mark>"));
    assert!(html_text.contains("id=\"traceshow-manifest\""));
    // Verify </script> inside log output was escaped in the JSON script tag.
    let script_body = html_text
        .split("id=\"traceshow-manifest\">")
        .nth(1)
        .unwrap()
        .split("</script>")
        .next()
        .unwrap();
    let manifest_parsed: Value = serde_json::from_str(script_body).unwrap();
    assert_eq!(manifest_parsed["schema_version"], 1);
    assert_eq!(manifest_parsed["index"]["storage_format"], 5);
    assert_eq!(manifest_parsed["tables"][0]["template"], "shell-calls");
    assert!(out_manifest.exists());

    // 3. Refuses overwrite without --force; succeeds with --force and identical bytes.
    let overwrite_err = cmd(root)
        .args(["render", "--no-timestamp", "-o"])
        .arg(&out_html)
        .arg(&report_mdx)
        .output()
        .unwrap();
    assert!(!overwrite_err.status.success());
    assert!(
        String::from_utf8_lossy(&overwrite_err.stderr).contains("--force"),
        "expected --force hint"
    );

    let forced = data(
        &cmd(root)
            .args(["render", "--no-timestamp", "--force", "-o"])
            .arg(&out_html)
            .arg(&report_mdx)
            .output()
            .unwrap(),
    );
    assert_eq!(forced["bytes"], rendered["bytes"]);
    assert_eq!(fs::read_to_string(&out_html).unwrap(), html_text);

    // 4. `-o -` streams HTML to stdout and JSON summary envelope to stderr.
    let streamed = cmd(root)
        .args(["render", "--no-timestamp", "-o", "-"])
        .arg(&report_mdx)
        .output()
        .unwrap();
    assert!(streamed.status.success());
    assert!(String::from_utf8_lossy(&streamed.stdout).starts_with("<!DOCTYPE html>"));
    let stderr_env: Value = serde_json::from_slice(&streamed.stderr).unwrap();
    assert_eq!(stderr_env["data"]["output_path"], "-");

    // 5. `--from-session` scaffolds valid MDX that passes `--check`.
    let scaffold_path = root.join("scaffold.mdx");
    let scaffold = data(
        &cmd(root)
            .args(["render", "--from-session", &session_a_id.to_string(), "-o"])
            .arg(&scaffold_path)
            .output()
            .unwrap(),
    );
    assert!(scaffold["items_included"].as_u64().unwrap() >= 2);
    let scaffold_check = data(
        &cmd(root)
            .args(["render", "--check"])
            .arg(&scaffold_path)
            .output()
            .unwrap(),
    );
    assert_eq!(scaffold_check["valid"], true);

    // 6. Batch `record verify --all` succeeds while source files exist.
    let batch_ok = data(
        &cmd(root)
            .args(["record", "verify", "--all"])
            .output()
            .unwrap(),
    );
    assert_eq!(batch_ok["total"], 6);
    assert_eq!(batch_ok["verified"], 6);
    assert_eq!(batch_ok["failed"], 0);

    // 7. Deleting source file: `--check` STILL passes (zero source I/O),
    //    while `render` honestly reports missing sources in header & unverified table.
    fs::remove_file(&trace_a).unwrap();
    let check_offline = data(
        &cmd(root)
            .args(["render", "--check"])
            .arg(&report_mdx)
            .output()
            .unwrap(),
    );
    assert_eq!(check_offline["valid"], true);

    let unverified_html = root.join("unverified.html");
    let unverified_report = data(
        &cmd(root)
            .args(["render", "--no-timestamp", "-o"])
            .arg(&unverified_html)
            .arg(&report_mdx)
            .output()
            .unwrap(),
    );
    assert!(
        unverified_report["verification"]["missing_source"]
            .as_u64()
            .unwrap()
            > 0
    );
    let unverified_text = fs::read_to_string(&unverified_html).unwrap();
    assert!(unverified_text.contains("unverified"));
    assert!(unverified_text.contains("Unverified evidence"));

    // 8. `schema capabilities` advertises `render`.
    let caps = data(&cmd(root).args(["schema", "capabilities"]).output().unwrap());
    let features = caps["capabilities"]["features"].as_array().unwrap();
    assert!(features.iter().any(|v| v == "render"));
}

#[test]
fn check_aggregates_errors_and_strict_promotes_warnings() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    seed_two_sessions(root);

    let bad = root.join("bad.mdx");
    fs::write(
        &bad,
        "<TraceItem id={999999} />\n<TraceItme id={1} />\n<Claim title=\"unclosed\">\n",
    )
    .unwrap();
    let out = cmd(root)
        .args(["render", "--check"])
        .arg(&bad)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(envelope["data"]["valid"], false);
    assert!(envelope["data"]["errors"].as_array().unwrap().len() >= 3);

    let warn_doc = root.join("warn.mdx");
    fs::write(&warn_doc, "Prose mentioning <Result> type.\n").unwrap();
    let ok = data(
        &cmd(root)
            .args(["render", "--check"])
            .arg(&warn_doc)
            .output()
            .unwrap(),
    );
    assert_eq!(ok["valid"], true);
    assert_eq!(ok["warnings"].as_array().unwrap().len(), 1);

    let strict = cmd(root)
        .args(["render", "--check", "--strict"])
        .arg(&warn_doc)
        .output()
        .unwrap();
    assert!(!strict.status.success());
}
