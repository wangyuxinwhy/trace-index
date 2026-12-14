//! End-to-end contract tests for opt-in `[[roots]]` external converters.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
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

#[cfg(unix)]
fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("chmod +x");
}

#[cfg(unix)]
fn create_test_converter(script_path: &Path, counter_path: &Path) {
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

src = sys.argv[1]
counter = {counter:?}
n = int(open(counter).read().strip()) if os.path.exists(counter) else 0
with open(counter, "w") as f:
    f.write(str(n + 1))

with open(src, "r", encoding="utf-8") as f:
    raw = json.load(f)

if raw.get("kind") == "skip":
    sys.exit(0)
if raw.get("kind") == "fail":
    sys.stderr.write("intentional converter failure\n")
    sys.exit(2)
if raw.get("kind") == "bad_header":
    print(json.dumps({{"type": "not_canonical"}}))
    sys.exit(0)

print(json.dumps({{
    "format": "trace-index/v1",
    "type": "session",
    "runtime": raw["runtime"],
    "id": raw["id"],
    "name": raw.get("name"),
    "ts": raw.get("ts"),
}}))
for idx, turn in enumerate(raw.get("turns", [])):
    print(json.dumps({{"type": "loop_start", "id": f"t-{{idx}}", "ts": turn["ts"]}}))
    print(json.dumps({{"type": "item", "role": "human.request", "ts": turn["ts"], "text": turn["q"]}}))
    print(json.dumps({{"type": "item", "role": "agent.commentary", "ts": turn["ts"] + 100, "text": turn["a"]}}))
    print(json.dumps({{"type": "loop_end", "ts": turn["ts"] + 100, "outcome": "completed"}}))
"#,
        counter = counter_path.to_str().unwrap()
    );
    write_executable(script_path, &script);
}

#[cfg(unix)]
fn write_converter_config(
    config_path: &Path,
    db_path: &Path,
    raw_dir: &Path,
    converter_path: &Path,
) {
    let body = format!(
        "schema_version = 1\ndatabase = {:?}\n\n[[roots]]\nlabel = \"custom-raw\"\npath = {:?}\ninclude = [\"*.json\"]\nconverter = [{:?}]\nconverter_timeout_secs = 15\nconverter_max_output_bytes = 1048576\n",
        db_path.to_str().unwrap(),
        raw_dir.to_str().unwrap(),
        converter_path.to_str().unwrap(),
    );
    fs::write(config_path, body).expect("write config.toml");
}

#[cfg(unix)]
fn read_counter(path: &Path) -> usize {
    fs::read_to_string(path)
        .expect("read counter")
        .trim()
        .parse()
        .expect("parse counter")
}

#[cfg(unix)]
#[test]
fn root_converter_materializes_caches_verifies_and_isolates_failures() {
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("index.sqlite");
    let config = dir.path().join("config.toml");
    let raw_dir = dir.path().join("raw");
    fs::create_dir_all(&raw_dir).expect("create raw dir");

    let script = dir.path().join("convert.py");
    let counter = dir.path().join("invocations.txt");
    create_test_converter(&script, &counter);
    write_converter_config(&config, &db, &raw_dir, &script);

    let chat_file = raw_dir.join("chat-1.json");
    let state_file = raw_dir.join("state.json");
    let ignored_file = raw_dir.join("notes.txt");
    fs::write(
        &chat_file,
        serde_json::to_string(&json!({
            "runtime": "custom-ide",
            "id": "conv-1",
            "name": "Fix converter cache",
            "ts": 1_765_706_400_000_i64,
            "turns": [{"ts": 1_765_706_401_000_i64, "q": "Check caching", "a": "Cache works"}]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(&state_file, "{\"kind\":\"skip\"}\n").unwrap();
    fs::write(&ignored_file, "ignored plain text\n").unwrap();

    let cfg_str = config.to_str().unwrap();
    let check = run_json(&["--config", cfg_str, "config", "check"]);
    assert_eq!(check["data"]["valid"], true);
    assert_eq!(check["data"]["configured_sync_ready"], true);

    // First sync invokes converter for chat-1.json + state.json (notes.txt ignored).
    let sync1 = run_json(&["--config", cfg_str, "index", "sync"]);
    assert_eq!(sync1["data"]["indexed_files"], 1);
    assert_eq!(sync1["data"]["skipped_files"], 1);
    assert_eq!(sync1["data"]["failed_files"], 0);
    assert_eq!(read_counter(&counter), 2);

    // Steady-state second sync hits cache: ZERO converter invocations.
    let sync2 = run_json(&["--config", cfg_str, "index", "sync"]);
    assert_eq!(sync2["data"]["indexed_files"], 0);
    assert_eq!(sync2["data"]["unchanged_files"], 1);
    assert_eq!(sync2["data"]["skipped_files"], 1);
    assert_eq!(read_counter(&counter), 2);

    // Query and verify succeed read-only even if converter fails or disappears later.
    let q = run_json(&[
        "--config",
        cfg_str,
        "query",
        "run",
        "SELECT runtime, native_id, name FROM sessions",
    ]);
    assert_eq!(q["data"]["rows"][0]["runtime"], "custom-ide");
    assert_eq!(q["data"]["rows"][0]["native_id"], "conv-1");
    assert_eq!(q["data"]["rows"][0]["name"], "Fix converter cache");

    // Mutating chat-1.json to a failing input must fail the sync WITHOUT wiping prior evidence.
    fs::write(&chat_file, "{\"kind\":\"fail\"}\n").unwrap();
    let failed_out = cli()
        .args(["--config", cfg_str, "index", "sync"])
        .output()
        .expect("run failing sync");
    assert!(!failed_out.status.success());
    let failed_json: Value = serde_json::from_slice(&failed_out.stdout).expect("parse JSON");
    assert_eq!(failed_json["data"]["failed_files"], 1);
    assert_eq!(read_counter(&counter), 3);

    // Previously indexed session and materialized record verification stay intact!
    fs::remove_file(&script).expect("delete converter script to prove read-only verify");
    let verified = run_json(&["--config", cfg_str, "record", "verify", "--all"]);
    assert_eq!(verified["data"]["failed"], 0);
    assert_eq!(verified["data"]["verified"], verified["data"]["total"]);
    assert!(verified["data"]["total"].as_u64().unwrap() >= 5);

    let caps = run_json(&["schema", "capabilities"]);
    let features = caps["data"]["capabilities"]["features"].as_array().unwrap();
    assert!(features.iter().any(|f| f == "root-converters"));
}

#[test]
fn config_validation_rejects_incomplete_or_missing_converter_settings() {
    let dir = tempdir().expect("tempdir");
    let raw_dir = dir.path().join("raw");
    fs::create_dir_all(&raw_dir).unwrap();

    // `include` without `converter` fails config loading.
    let bad1 = dir.path().join("bad1.toml");
    fs::write(
        &bad1,
        format!(
            "schema_version = 1\n[[roots]]\npath = {:?}\ninclude = [\"*.json\"]\n",
            raw_dir.to_str().unwrap()
        ),
    )
    .unwrap();
    let out1 = cli()
        .args(["--config", bad1.to_str().unwrap(), "config", "show"])
        .output()
        .unwrap();
    assert!(!out1.status.success());
    assert!(
        String::from_utf8_lossy(&out1.stderr).contains("requires"),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );

    // `converter` without `include` fails config loading.
    let bad2 = dir.path().join("bad2.toml");
    fs::write(
        &bad2,
        format!(
            "schema_version = 1\n[[roots]]\npath = {:?}\nconverter = [\"/bin/true\"]\n",
            raw_dir.to_str().unwrap()
        ),
    )
    .unwrap();
    let out2 = cli()
        .args(["--config", bad2.to_str().unwrap(), "config", "show"])
        .output()
        .unwrap();
    assert!(!out2.status.success());

    // Non-existent explicit converter path fails `config check` with `converter_unavailable`.
    let missing_exe: PathBuf = dir.path().join("missing-converter");
    let bad3 = dir.path().join("bad3.toml");
    fs::write(
        &bad3,
        format!(
            "schema_version = 1\n[[roots]]\npath = {:?}\ninclude = [\"*.json\"]\nconverter = [{:?}]\n",
            raw_dir.to_str().unwrap(),
            missing_exe.to_str().unwrap()
        ),
    )
    .unwrap();
    let out3 = cli()
        .args(["--config", bad3.to_str().unwrap(), "config", "check"])
        .output()
        .unwrap();
    assert!(!out3.status.success());
    let report: Value = serde_json::from_slice(&out3.stdout).expect("parse check JSON");
    assert_eq!(report["data"]["valid"], false);
    assert!(
        report["data"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "converter_unavailable")
    );
}
