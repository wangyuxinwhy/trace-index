use std::collections::HashMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;

fn current_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        (os, arch) => panic!("unsupported test platform {os}/{arch}"),
    }
}

struct MockReleaseServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockReleaseServer {
    fn start(routes: HashMap<String, Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on listener");
        let addr = listener.local_addr().expect("local addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        hits_bg.fetch_add(1, Ordering::Relaxed);
                        if let Some(body) = routes.get(path) {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes());
                            let _ = stream.write_all(body);
                        } else {
                            let _ = stream.write_all(
                                b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found",
                            );
                        }
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}/releases"),
            hits,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Relaxed)
    }
}

impl Drop for MockReleaseServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn sha256_file_cmd(path: &Path) -> String {
    let out = if cfg!(target_os = "macos") {
        Command::new("shasum")
            .args(["-a", "256"])
            .arg(path)
            .output()
            .expect("shasum")
    } else {
        Command::new("sha256sum")
            .arg(path)
            .output()
            .expect("sha256sum")
    };
    assert!(out.status.success());
    String::from_utf8(out.stdout)
        .expect("utf8")
        .split_whitespace()
        .next()
        .expect("digest")
        .to_ascii_lowercase()
}

fn build_mock_archive(dir: &Path, version: &str, target: &str) -> (String, Vec<u8>, String) {
    let stage = dir.join(format!("stage-{version}"));
    fs::create_dir_all(&stage).expect("mkdir stage");
    fs::write(stage.join("LICENSE"), "MIT\n").expect("write LICENSE");
    let fake_bin = stage.join("trace-index");
    fs::write(
        &fake_bin,
        format!("#!/bin/sh\necho 'trace-index {version}'\n"),
    )
    .expect("write fake bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    let archive_name = format!("trace-index-v{version}-{target}.tar.gz");
    let archive_path = dir.join(&archive_name);
    let tar = Command::new("tar")
        .arg("-czf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&stage)
        .arg("LICENSE")
        .arg("trace-index")
        .output()
        .expect("tar -czf");
    assert!(
        tar.status.success(),
        "tar failed: {}",
        String::from_utf8_lossy(&tar.stderr)
    );
    let bytes = fs::read(&archive_path).expect("read archive");
    let digest = sha256_file_cmd(&archive_path);
    (archive_name, bytes, digest)
}

fn seed_tiny_index(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let db_path = dir.join("index.sqlite");
    let trace_path = dir.join("trace.jsonl");
    let config_enabled = dir.join("config-enabled.toml");
    let config_disabled = dir.join("config-disabled.toml");
    fs::write(&config_enabled, "schema_version = 1\n").expect("write enabled config");
    fs::write(
        &config_disabled,
        "schema_version = 1\nupdate_check = false\n",
    )
    .expect("write disabled config");

    let lines = [
        json!({"type":"session_meta","payload":{"id":"upd-sess","cwd":"/tmp"}}),
        json!({"type":"event_msg","payload":{"type":"user_message","message":"hello update test"}}),
        json!({"type":"event_msg","payload":{"type":"task_complete"}}),
    ];
    fs::write(
        &trace_path,
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .expect("write trace");
    let sync = Command::new(env!("CARGO_BIN_EXE_trace-index"))
        .env("TRACE_INDEX_NO_UPDATE_CHECK", "1")
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "index",
            "sync",
            trace_path.to_str().unwrap(),
        ])
        .output()
        .expect("sync");
    assert!(sync.status.success());
    (db_path, config_enabled, config_disabled)
}

fn run_cached_cmd(
    cache_path: &Path,
    base_url: &str,
    args: &[&str],
    env_disable: bool,
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_trace-index"));
    cmd.env_remove("CI")
        .env("TRACE_INDEX_DIST_BASE_URL", base_url)
        .env("TRACE_INDEX_ALLOW_HTTP", "1")
        .env("TRACE_INDEX_UPDATE_CACHE", cache_path);
    if env_disable {
        cmd.env("TRACE_INDEX_NO_UPDATE_CHECK", "1");
    } else {
        cmd.env_remove("TRACE_INDEX_NO_UPDATE_CHECK");
    }
    cmd.args(args).output().expect("run trace-index")
}

#[test]
fn update_check_and_option_b_cached_notices_respect_zero_pollution_and_opt_out() {
    let dir = tempdir().expect("tempdir");
    let cache_path = dir.path().join("update-check.json");
    let (db_path, config_enabled, config_disabled) = seed_tiny_index(dir.path());
    let db_str = db_path.to_str().unwrap();
    let cfg_on = config_enabled.to_str().unwrap();
    let cfg_off = config_disabled.to_str().unwrap();

    let mut routes = HashMap::new();
    routes.insert(
        "/releases/latest/download/latest".to_owned(),
        b"9.9.9\n".to_vec(),
    );
    let server = MockReleaseServer::start(routes);

    // 1. Explicit `update --check` discovers 9.9.9 and writes the 24h cache.
    let check_out = run_cached_cmd(
        &cache_path,
        &server.base_url,
        &[
            "update",
            "--check",
            "--allow-http",
            "--base-url",
            &server.base_url,
        ],
        false,
    );
    assert!(
        check_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );
    assert!(check_out.stderr.is_empty());
    let check_json: Value = serde_json::from_slice(&check_out.stdout).expect("json");
    assert_eq!(check_json["data"]["status"], "update_available");
    assert_eq!(check_json["data"]["target_version"], "9.9.9");
    assert_eq!(check_json["data"]["update_available"], true);
    assert!(cache_path.exists());
    let hits_after_check = server.hits();
    assert_eq!(hits_after_check, 1);

    // 2. `index status` and `config check` surface cached `data.update` with ZERO network hits and EMPTY stderr.
    for sub in [["index", "status"], ["config", "check"]] {
        let out = run_cached_cmd(
            &cache_path,
            &server.base_url,
            &["--config", cfg_on, "--db", db_str, sub[0], sub[1]],
            false,
        );
        assert!(out.status.success());
        assert!(out.stderr.is_empty());
        let parsed: Value = serde_json::from_slice(&out.stdout).expect("json");
        assert_eq!(parsed["data"]["update"]["latest_version"], "9.9.9");
        assert_eq!(server.hits(), hits_after_check);
    }

    // 3. Opt-out via `update_check = false` and via `TRACE_INDEX_NO_UPDATE_CHECK=1` omits `data.update`.
    let off_cfg = run_cached_cmd(
        &cache_path,
        &server.base_url,
        &["--config", cfg_off, "--db", db_str, "config", "check"],
        false,
    );
    assert!(off_cfg.status.success());
    let off_cfg_json: Value = serde_json::from_slice(&off_cfg.stdout).expect("json");
    assert!(off_cfg_json["data"].get("update").is_none());

    let off_env = run_cached_cmd(
        &cache_path,
        &server.base_url,
        &["--config", cfg_on, "--db", db_str, "index", "status"],
        true,
    );
    assert!(off_env.status.success());
    let off_env_json: Value = serde_json::from_slice(&off_env.stdout).expect("json");
    assert!(off_env_json["data"].get("update").is_none());

    // 4. Hot-path `query template run --format tsv` NEVER hits network and keeps stderr 100% empty.
    let q_out = run_cached_cmd(
        &cache_path,
        &server.base_url,
        &[
            "--config",
            cfg_on,
            "--db",
            db_str,
            "query",
            "template",
            "run",
            "recent-sessions",
            "--format",
            "tsv",
        ],
        false,
    );
    assert!(q_out.status.success() && q_out.stderr.is_empty());
    assert_eq!(server.hits(), hits_after_check);

    // 5. `CI=1` disables passive checks.
    let ci_out = Command::new(env!("CARGO_BIN_EXE_trace-index"))
        .env("CI", "1")
        .env_remove("TRACE_INDEX_NO_UPDATE_CHECK")
        .env("TRACE_INDEX_UPDATE_CACHE", &cache_path)
        .args(["--config", cfg_on, "--db", db_str, "index", "status"])
        .output()
        .expect("index status under CI");
    assert!(ci_out.status.success());
    let ci_json: Value = serde_json::from_slice(&ci_out.stdout).expect("json");
    assert!(ci_json["data"].get("update").is_none());
}

#[test]
fn update_does_not_downgrade_newer_binary_and_rejects_unexpected_tar_entries() {
    let dir = tempdir().expect("tempdir");
    let cache_path = dir.path().join("update-check.json");

    // 0. Plain HTTP without `--allow-http` is rejected.
    let http_err = Command::new(env!("CARGO_BIN_EXE_trace-index"))
        .args([
            "update",
            "--check",
            "--base-url",
            "http://127.0.0.1:9/releases",
        ])
        .output()
        .expect("http without allow-http");
    assert!(!http_err.status.success());
    assert!(String::from_utf8_lossy(&http_err.stderr).contains("--allow-http"));

    // 1. When latest published version (0.0.1) is older than CURRENT_VERSION, plain `update` returns up_to_date.
    let mut old_routes = HashMap::new();
    old_routes.insert(
        "/releases/latest/download/latest".to_owned(),
        b"0.0.1\n".to_vec(),
    );
    let old_server = MockReleaseServer::start(old_routes);
    let out = Command::new(env!("CARGO_BIN_EXE_trace-index"))
        .env("TRACE_INDEX_UPDATE_CACHE", &cache_path)
        .args(["update", "--allow-http", "--base-url", &old_server.base_url])
        .output()
        .expect("update against older latest");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(parsed["data"]["status"], "up_to_date");
    assert_eq!(parsed["data"]["update_available"], false);

    // 2. Archive containing unexpected file entry is rejected before extraction/replacement.
    let target = current_target();
    let stage = dir.path().join("bad-stage");
    fs::create_dir_all(&stage).expect("mkdir bad-stage");
    fs::write(stage.join("LICENSE"), "MIT\n").expect("write LICENSE");
    fs::write(stage.join("trace-index"), "#!/bin/sh\necho ok\n").expect("write bin");
    fs::write(stage.join("extra.txt"), "evil\n").expect("write extra");
    let archive_name = format!("trace-index-v9.9.8-{target}.tar.gz");
    let archive_path = dir.path().join(&archive_name);
    let tar = Command::new("tar")
        .args(["-czf"])
        .arg(&archive_path)
        .arg("-C")
        .arg(&stage)
        .args(["LICENSE", "trace-index", "extra.txt"])
        .output()
        .expect("tar");
    assert!(tar.status.success());
    let digest = sha256_file_cmd(&archive_path);
    let route = format!("/releases/download/v9.9.8/{archive_name}");
    let mut bad_tar_routes = HashMap::new();
    bad_tar_routes.insert(route.clone(), fs::read(&archive_path).expect("read tar"));
    bad_tar_routes.insert(
        format!("{route}.sha256"),
        format!("{digest}  {archive_name}\n").into_bytes(),
    );
    let bad_tar_server = MockReleaseServer::start(bad_tar_routes);
    let err_out = Command::new(env!("CARGO_BIN_EXE_trace-index"))
        .env("TRACE_INDEX_UPDATE_CACHE", &cache_path)
        .args([
            "update",
            "--version",
            "9.9.8",
            "--allow-http",
            "--base-url",
            &bad_tar_server.base_url,
        ])
        .output()
        .expect("update with bad tar");
    assert!(!err_out.status.success());
    assert!(
        String::from_utf8_lossy(&err_out.stderr).contains("unexpected entries"),
        "stderr: {}",
        String::from_utf8_lossy(&err_out.stderr)
    );
}

#[test]
fn update_verifies_sha256_and_atomically_replaces_isolated_binary_copy() {
    let dir = tempdir().expect("tempdir");
    let target = current_target();
    let cache_path = dir.path().join("update-check.json");

    // Copy the compiled binary into an isolated directory so `current_exe()` self-replaces only the copy.
    let bin_dir = dir.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("mkdir bin");
    let copied_bin = bin_dir.join("trace-index");
    fs::copy(env!("CARGO_BIN_EXE_trace-index"), &copied_bin).expect("copy trace-index binary");

    let (archive_name, archive_bytes, good_sha) = build_mock_archive(dir.path(), "9.9.9", target);
    let archive_route = format!("/releases/download/v9.9.9/{archive_name}");
    let sha_route = format!("{archive_route}.sha256");

    // 1. Bad SHA-256 MUST fail and leave the binary intact.
    let mut bad_routes = HashMap::new();
    bad_routes.insert(
        "/releases/latest/download/latest".to_owned(),
        b"9.9.9\n".to_vec(),
    );
    bad_routes.insert(archive_route.clone(), archive_bytes.clone());
    bad_routes.insert(
        sha_route.clone(),
        format!("{}  {archive_name}\n", "0".repeat(64)).into_bytes(),
    );
    let bad_server = MockReleaseServer::start(bad_routes);

    let fail_out = Command::new(&copied_bin)
        .env("TRACE_INDEX_UPDATE_CACHE", &cache_path)
        .args(["update", "--allow-http", "--base-url", &bad_server.base_url])
        .output()
        .expect("run update with bad sha");
    assert!(!fail_out.status.success());
    assert!(
        String::from_utf8_lossy(&fail_out.stderr).contains("SHA-256 mismatch"),
        "stderr: {}",
        String::from_utf8_lossy(&fail_out.stderr)
    );

    // 2. Valid SHA-256 succeeds, verifies --version, and atomically replaces copied_bin.
    let mut good_routes = HashMap::new();
    good_routes.insert(
        "/releases/latest/download/latest".to_owned(),
        b"9.9.9\n".to_vec(),
    );
    good_routes.insert(archive_route, archive_bytes);
    good_routes.insert(
        sha_route,
        format!("{good_sha}  {archive_name}\n").into_bytes(),
    );
    let good_server = MockReleaseServer::start(good_routes);

    let ok_out = Command::new(&copied_bin)
        .env("TRACE_INDEX_UPDATE_CACHE", &cache_path)
        .args([
            "update",
            "--allow-http",
            "--base-url",
            &good_server.base_url,
        ])
        .output()
        .expect("run update with good sha");
    assert!(
        ok_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_json: Value = serde_json::from_slice(&ok_out.stdout).expect("json");
    assert_eq!(ok_json["data"]["status"], "updated");
    assert_eq!(ok_json["data"]["target_version"], "9.9.9");
    assert_eq!(ok_json["data"]["sha256"], good_sha);
    let hints = ok_json["data"]["hints"].as_array().expect("hints array");
    assert!(
        hints
            .iter()
            .any(|h| h.as_str().unwrap_or("").contains("docs get skill"))
    );

    // Executing the replaced binary now reports `trace-index 9.9.9`.
    let ver_out = Command::new(&copied_bin)
        .arg("--version")
        .output()
        .expect("replaced --version");
    assert!(ver_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&ver_out.stdout).trim(),
        "trace-index 9.9.9"
    );
}

fn agent_manifest(version: &str, changes: &[Value]) -> HashMap<String, Vec<u8>> {
    let mut runtimes = Vec::new();
    let mut features = Vec::new();
    for change in changes {
        let id = change["capability_id"].as_str().unwrap();
        let runtime = change["runtime"].as_str();
        if let Some(runtime) = runtime {
            runtimes.push(runtime);
        }
        if Some(id) != runtime {
            features.push(id);
        }
    }
    agent_manifest_with_inventory(
        version,
        changes,
        &json!({"templates": [], "runtimes": runtimes, "features": features}),
        &json!({}),
    )
}

fn agent_manifest_with_inventory(
    version: &str,
    changes: &[Value],
    capabilities: &Value,
    versions: &Value,
) -> HashMap<String, Vec<u8>> {
    HashMap::from([(
        "/releases/latest/download/manifest.json".to_owned(),
        serde_json::to_vec(&json!({
            "schema_version": 1, "version": version,
            "artifacts": [{"target": current_target()}], "changes": changes,
            "capabilities": capabilities, "capability_versions": versions
        }))
        .expect("serialize manifest"),
    )])
}

fn agent_update_command(root: &Path, config: &Path, server: &MockReleaseServer) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_trace-index"));
    command
        .env_remove("CI")
        .env_remove("TRACE_INDEX_NO_UPDATE_CHECK")
        .env("HOME", root)
        .env("TRACE_INDEX_UPDATE_CACHE", root.join("version-cache.json"))
        .args(["--config", config.to_str().expect("config path"), "update"])
        .args(["--allow-http", "--base-url", &server.base_url]);
    command
}

fn read_update_output(command: &mut Command) -> Value {
    parse_update_output(&command.output().expect("run agent update"))
}

fn parse_update_output(out: &Output) -> Value {
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    serde_json::from_slice::<Value>(&out.stdout).expect("agent update JSON")["data"].clone()
}

#[test]
fn explicit_capability_checks_are_cached_without_affecting_trace_queries() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let (db, config, _) = seed_tiny_index(root);
    let server = MockReleaseServer::start(agent_manifest(
        "9.9.9",
        &[
            json!({
                "capability_id": "history-tools", "introduced_in": "9.1.0", "audience": "all",
                "summary": "Search past tool outputs."
            }),
            json!({
                "capability_id": "read-items", "introduced_in": "9.1.0", "audience": "all",
                "summary": "A feature the binary already has."
            }),
        ],
    ));
    let query = || {
        Command::new(env!("CARGO_BIN_EXE_trace-index"))
            .env("TRACE_INDEX_DIST_BASE_URL", &server.base_url)
            .args([
                "--config",
                config.to_str().unwrap(),
                "--db",
                db.to_str().unwrap(),
            ])
            .args([
                "query",
                "template",
                "run",
                "recent-sessions",
                "--format",
                "tsv",
            ])
            .output()
            .expect("query")
    };
    assert!(query().status.success());
    assert_eq!(server.hits(), 0);

    let check = || {
        read_update_output(
            agent_update_command(root, &config, &server).args(["--check", "--cached"]),
        )
    };
    let notice = check();
    assert_eq!(notice["status"], "matching_changes");
    assert_eq!(notice["latest_version"], "9.9.9");
    assert_eq!(notice["recommended_version"], "9.9.9");
    assert_eq!(notice["changes"].as_array().unwrap().len(), 1);
    assert_eq!(notice["changes"][0]["reason"], "general_update");
    assert_eq!(notice["changes"][0]["introduced_in"], "9.1.0");
    // A mirror check cannot offer an upgrade command against the default source.
    assert!(notice.get("upgrade_command").is_none());
    assert_eq!(check()["status"], "matching_changes");
    assert_eq!(server.hits(), 1);

    let cached: Value =
        serde_json::from_slice(&fs::read(root.join("version-cache.json")).unwrap()).unwrap();
    assert!(cached["capabilities_checked"].as_bool().unwrap());
    assert_eq!(cached["manifest"]["version"], "9.9.9");
    assert!(!root.join("version-cache.agent-manifests").exists());
    assert!(!root.join("version-cache.agent-notices").exists());
    let queried = query();
    assert!(queried.status.success() && queried.stderr.is_empty());
    assert_eq!(server.hits(), 1);
}

#[test]
fn requested_support_uses_the_compiled_and_published_inventories() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let (_, config, _) = seed_tiny_index(root);
    let server = MockReleaseServer::start(agent_manifest_with_inventory(
        "9.9.9",
        &[
            json!({
                "capability_id": "retired-template", "introduced_in": "0.7.0", "audience": "all",
                "summary": "An old declaration for a removed template."
            }),
            json!({
                "capability_id": "missing-template", "introduced_in": "0.7.0", "audience": "on_request",
                "summary": "A template in the published binary but missing locally."
            }),
        ],
        &json!({"templates": ["missing-template", "unannounced-template"], "runtimes": [], "features": []}),
        &json!({"missing-template": "0.7.0", "unannounced-template": "9.0.0", "retired-template": "0.7.0"}),
    ));
    let check = |id: &str| {
        read_update_output(agent_update_command(root, &config, &server).args([
            "--check",
            "--cached",
            "--capability",
            id,
        ]))
    };
    let local = check("read-items");
    assert_eq!(
        local["requested_support"][0],
        json!({
            "id": "read-items", "kind": "capability", "installed": true, "latest_release": false
        })
    );
    assert!(local.get("recommended_version").is_none());
    let retired = check("retired-template");
    assert_eq!(retired["requested_support"][0]["latest_release"], false);
    assert_eq!(retired["changes"], json!([]));
    assert!(retired.get("recommended_version").is_none());

    let supported = check("missing-template");
    assert_eq!(supported["requested_support"][0]["installed"], false);
    assert_eq!(supported["requested_support"][0]["latest_release"], true);
    assert_eq!(supported["changes"][0]["introduced_in"], "0.7.0");
    assert_eq!(supported["recommended_version"], "9.9.9");
    let without_notice = check("unannounced-template");
    assert_eq!(without_notice["status"], "upgrade_available");
    assert_eq!(
        without_notice["requested_support"][0]["first_verified_release"],
        "9.0.0"
    );
    assert_eq!(without_notice["recommended_version"], "9.9.9");
    assert_eq!(without_notice["changes"], json!([]));
    assert_eq!(server.hits(), 1);

    let both = read_update_output(agent_update_command(root, &config, &server).args([
        "--check",
        "--cached",
        "--capability",
        "missing-template",
        "--runtime",
        "workbuddy",
    ]));
    assert_eq!(both["requested_support"][1]["installed"], true);
    assert_eq!(both["requested_support"][1]["latest_release"], false);
    assert!(both.get("recommended_version").is_none());
}

#[test]
fn published_capability_requires_a_compatible_artifact_for_a_prebuilt_upgrade() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let (_, config, _) = seed_tiny_index(root);
    let manifest = json!({
        "schema_version": 1,
        "version": "9.9.9",
        "artifacts": [],
        "capabilities": {"templates": ["new-template"], "runtimes": [], "features": []}
    });
    let server = MockReleaseServer::start(HashMap::from([(
        "/releases/latest/download/manifest.json".to_owned(),
        serde_json::to_vec(&manifest).unwrap(),
    )]));
    let checked = read_update_output(agent_update_command(root, &config, &server).args([
        "--check",
        "--cached",
        "--capability",
        "new-template",
    ]));
    assert_eq!(checked["requested_support"][0]["latest_release"], true);
    assert!(checked.get("recommended_version").is_none());
    assert!(checked.get("upgrade_command").is_none());
}

#[test]
fn release_declarations_without_a_compiled_inventory_do_not_trigger_notices() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let (_, config, _) = seed_tiny_index(root);
    let manifest = json!({
        "schema_version": 1,
        "version": "9.9.9",
        "artifacts": [{"target": current_target()}],
        "changes": [{
            "capability_id": "unverified-template",
            "audience": "all",
            "summary": "A declaration without published capability evidence.",
            "introduced_in": "9.9.9"
        }]
    });
    let server = MockReleaseServer::start(HashMap::from([(
        "/releases/latest/download/manifest.json".to_owned(),
        serde_json::to_vec(&manifest).unwrap(),
    )]));
    let checked = read_update_output(agent_update_command(root, &config, &server).args([
        "--check",
        "--cached",
        "--capability",
        "unverified-template",
    ]));
    assert_eq!(checked["status"], "capabilities_unavailable");
    assert_eq!(
        checked["requested_support"][0]["latest_release"],
        Value::Null
    );
    assert_eq!(checked["changes"], json!([]));
    assert!(checked.get("recommended_version").is_none());
}

#[test]
fn runtime_and_optional_capability_checks_require_explicit_task_intent() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let (_, config, off) = seed_tiny_index(root);
    let server = MockReleaseServer::start(agent_manifest(
        "9.9.9",
        &[
            json!({
                "capability_id": "example-runtime", "introduced_in": "9.2.0", "audience": "runtime",
                "runtime": "example-runtime", "trace_roots": [".example/sessions"],
                "summary": "Index Example Runtime sessions."
            }),
            json!({
                "capability_id": "opt-in-template", "introduced_in": "9.3.0", "audience": "on_request",
                "summary": "Read opt-in template results."
            }),
        ],
    ));
    let check = |config: &Path, args: &[&str]| {
        read_update_output(
            agent_update_command(root, config, &server)
                .args(["--check", "--cached"])
                .args(args),
        )
    };
    assert_eq!(check(&off, &[])["status"], "disabled");
    assert_eq!(server.hits(), 0);
    let trace_dir = root.join(".example/sessions");
    fs::create_dir_all(&trace_dir).expect("create isolated Runtime root");
    fs::write(trace_dir.join("readme.txt"), "").expect("non-trace file");
    let trace_file = trace_dir.join("session.jsonl");
    fs::write(&trace_file, b"{\"event\":\"session_start\"}\n").expect("isolated trace file");
    assert_eq!(check(&config, &[])["status"], "no_matching_changes");

    let explicit = check(&config, &["--runtime", "example-runtime"]);
    assert_eq!(explicit["changes"][0]["reason"], "requested_runtime");
    assert_eq!(explicit["changes"][0]["introduced_in"], "9.2.0");
    let capability = check(&config, &["--capability", "opt-in-template", "--refresh"]);
    assert_eq!(capability["changes"][0]["reason"], "requested_capability");
    assert_eq!(capability["changes"][0]["introduced_in"], "9.3.0");
    assert_eq!(server.hits(), 2);

    assert_eq!(check(&config, &[])["changes"], json!([]));

    let broken_server = MockReleaseServer::start(HashMap::new());
    let unavailable = read_update_output(
        agent_update_command(root, &config, &broken_server).args(["--check", "--cached"]),
    );
    assert_eq!(unavailable["status"], "unavailable");
}

#[test]
fn capability_checks_share_the_passive_cache_and_expire_after_twenty_four_hours() {
    let dir = tempdir().expect("tempdir");
    let root = dir.path();
    let (db, config, _) = seed_tiny_index(root);
    let first = MockReleaseServer::start(agent_manifest("9.9.9", &[]));
    let check = |server: &MockReleaseServer| {
        read_update_output(
            agent_update_command(root, &config, server).args(["--check", "--cached"]),
        )
    };
    assert_eq!(check(&first)["latest_version"], "9.9.9");
    let cache_path = root.join("version-cache.json");
    let status = Command::new(env!("CARGO_BIN_EXE_trace-index"))
        .env_remove("CI")
        .env_remove("TRACE_INDEX_NO_UPDATE_CHECK")
        .env("TRACE_INDEX_DIST_BASE_URL", &first.base_url)
        .env("TRACE_INDEX_ALLOW_HTTP", "1")
        .env("TRACE_INDEX_UPDATE_CACHE", &cache_path)
        .args([
            "--config",
            config.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "index",
            "status",
        ])
        .output()
        .unwrap();
    assert!(status.status.success() && status.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["data"]["update"]["latest_version"],
        "9.9.9"
    );
    assert_eq!(first.hits(), 1);
    let mut cached: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    let now = cached["checked_at_ms"].as_u64().unwrap();
    cached["checked_at_ms"] = json!(now - 2 * 60 * 60 * 1000);
    fs::write(&cache_path, cached.to_string()).unwrap();
    check(&first);
    assert_eq!(first.hits(), 1, "reuse the existing 24-hour TTL");
    cached["checked_at_ms"] = json!(now - 25 * 60 * 60 * 1000);
    fs::write(&cache_path, cached.to_string()).unwrap();
    check(&first);
    assert_eq!(first.hits(), 2, "refresh an expired cache");
    let second = MockReleaseServer::start(agent_manifest("8.8.8", &[]));
    assert_eq!(check(&second)["latest_version"], "8.8.8");
    assert_eq!(
        second.hits(),
        1,
        "do not reuse a different distribution's manifest"
    );
}

#[test]
fn capability_lookup_caches_unavailability_and_refresh_is_explicit() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let (_, config, _) = seed_tiny_index(root);
    let server = MockReleaseServer::start(HashMap::new());
    for _ in 0..2 {
        let checked = read_update_output(agent_update_command(root, &config, &server).args([
            "--check",
            "--cached",
            "--capability",
            "missing-template",
        ]));
        assert_eq!(checked["status"], "unavailable");
        assert_eq!(
            checked["requested_support"][0]["latest_release"],
            Value::Null
        );
        assert!(checked.get("recommended_version").is_none());
    }
    assert_eq!(server.hits(), 1);
    read_update_output(agent_update_command(root, &config, &server).args([
        "--check",
        "--cached",
        "--refresh",
    ]));
    assert_eq!(server.hits(), 2);
    for args in [
        ["--claim", "9.9.9"],
        ["--acknowledge", "9.9.9"],
        ["--claim-token", "token"],
    ] {
        let output = agent_update_command(root, &config, &server)
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
    assert_eq!(server.hits(), 2);
}
