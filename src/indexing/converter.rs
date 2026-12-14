//! Managed materialization for configured external `[[roots]]` converters.
//!
//! A root converter translates non-standard local files into `trace-index/v1`
//! canonical JSONL during explicit write operations (`index sync` and
//! `index watch`). Outputs are validated and atomically materialized under a
//! managed directory beside the index database so all read commands (`query`,
//! `render`, `record verify`) stay strictly read-only and deterministic without
//! executing external commands.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::adapters::adapter::is_valid_runtime_name;
use crate::adapters::runtime::canonical;
use crate::interface::output::SourceIndexResult;

/// Capability identifier published in `schema capabilities`.
pub(crate) const CAPABILITY_ID: &str = "root-converters";

/// Default per-file converter execution timeout in seconds.
pub const DEFAULT_CONVERTER_TIMEOUT_SECS: u64 = 30;
/// Default maximum stdout bytes accepted from one converter invocation (64 MiB).
pub const DEFAULT_CONVERTER_MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum stderr bytes captured for diagnostic reporting.
const MAX_STDERR_BYTES: usize = 16 * 1024;

/// Configuration for an external converter attached to one `[[roots]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootConverterConfig {
    pub command: Vec<String>,
    pub include: Vec<String>,
    pub timeout_secs: u64,
    pub max_output_bytes: usize,
}

impl RootConverterConfig {
    /// Returns `true` when `path` matches at least one `include` glob pattern
    /// relative to `root` (or by file name when a pattern contains no `/`).
    pub(crate) fn matches_path(&self, root: &Path, path: &Path) -> bool {
        let rel = path.strip_prefix(root).ok().and_then(|p| {
            let text = p.to_string_lossy();
            (!text.is_empty()).then(|| text.replace('\\', "/"))
        });
        let file_name = path.file_name().and_then(|name| name.to_str());
        self.include.iter().any(|pattern| {
            if pattern.contains('/') {
                rel.as_deref()
                    .is_some_and(|candidate| glob_matches(pattern, candidate))
            } else {
                file_name.is_some_and(|candidate| glob_matches(pattern, candidate))
            }
        })
    }

    fn cache_fingerprint(&self, root_label: Option<&str>) -> String {
        let mut hasher = blake3::Hasher::new();
        for arg in &self.command {
            hasher.update(arg.as_bytes());
            hasher.update(&[0]);
        }
        hasher.update(&self.max_output_bytes.to_le_bytes());
        hasher.update(&[0]);
        if let Some(label) = root_label {
            hasher.update(label.as_bytes());
        }
        hasher.finalize().to_hex().to_string()
    }
}

/// Derives the managed converter materialization directory beside `database_path`.
pub(crate) fn converted_dir_path(database_path: &Path) -> PathBuf {
    let mut os = database_path.as_os_str().to_os_string();
    os.push(".converted");
    PathBuf::from(os)
}

#[derive(Debug, Default)]
pub(crate) struct MaterializeOutcome {
    pub(crate) materialized_paths: Vec<PathBuf>,
    pub(crate) skipped: Vec<SourceIndexResult>,
    pub(crate) failed: Vec<SourceIndexResult>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheMeta {
    raw_path: String,
    raw_size: u64,
    raw_mtime_ns: i128,
    converter_hash: String,
    skipped: bool,
}

/// Discovers matching files under `root_path` and materializes them via `config`.
///
/// When `include_base` is supplied (e.g., targeted single-file `watch` events),
/// `include` patterns containing `/` are evaluated relative to `include_base`.
pub(crate) fn materialize_root(
    database_path: &Path,
    root_label: Option<&str>,
    root_path: &Path,
    include_base: Option<&Path>,
    config: &RootConverterConfig,
    rebuild: bool,
) -> Result<MaterializeOutcome> {
    let raw_meta = fs::symlink_metadata(root_path)
        .with_context(|| format!("failed to inspect converter root {}", root_path.display()))?;
    if raw_meta.file_type().is_symlink() {
        return Ok(MaterializeOutcome::default());
    }
    let canonical_root = root_path.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize converter root {}",
            root_path.display()
        )
    })?;
    let canonical_base =
        include_base.map(|base| base.canonicalize().unwrap_or_else(|_| base.to_path_buf()));
    let raw_files = discover_matching_files(&canonical_root, canonical_base.as_deref(), config)?;
    let converted_dir = converted_dir_path(database_path);
    let converter_hash = config.cache_fingerprint(root_label);

    let mut outcome = MaterializeOutcome::default();
    for raw_path in raw_files {
        match materialize_one(
            &converted_dir,
            root_label,
            &raw_path,
            config,
            &converter_hash,
            rebuild,
        ) {
            Ok(Some(materialized)) => outcome.materialized_paths.push(materialized),
            Ok(None) => outcome.skipped.push(converter_report(
                &raw_path,
                "skipped",
                Some("converter emitted empty output (skipped non-trace file)".to_owned()),
            )),
            Err(error) => outcome.failed.push(converter_report(
                &raw_path,
                "failed",
                Some(format!("{error:#}")),
            )),
        }
    }
    Ok(outcome)
}

/// Returns `true` when `root_path` contains at least one file matching `config`.
pub(crate) fn root_has_matching_file(
    root_path: &Path,
    include_base: Option<&Path>,
    config: &RootConverterConfig,
) -> bool {
    if fs::symlink_metadata(root_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return false;
    }
    let Ok(canonical_root) = root_path.canonicalize() else {
        return false;
    };
    let canonical_base =
        include_base.map(|base| base.canonicalize().unwrap_or_else(|_| base.to_path_buf()));
    discover_matching_files(&canonical_root, canonical_base.as_deref(), config)
        .is_ok_and(|files| !files.is_empty())
}

fn discover_matching_files(
    canonical_root: &Path,
    include_base: Option<&Path>,
    config: &RootConverterConfig,
) -> Result<Vec<PathBuf>> {
    let meta = fs::symlink_metadata(canonical_root)
        .with_context(|| format!("failed to inspect {}", canonical_root.display()))?;
    if meta.file_type().is_symlink() {
        return Ok(Vec::new());
    }
    if meta.is_file() {
        let base =
            include_base.unwrap_or_else(|| canonical_root.parent().unwrap_or(canonical_root));
        if config.matches_path(base, canonical_root) {
            return Ok(vec![canonical_root.to_path_buf()]);
        }
        return Ok(Vec::new());
    }
    if !meta.is_dir() {
        return Ok(Vec::new());
    }

    let match_base = include_base.unwrap_or(canonical_root);
    let mut found = BTreeSet::new();
    let mut stack = vec![canonical_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)
            .with_context(|| format!("failed to read directory {}", dir.display()))?
        {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            let child = dir.join(entry.file_name());
            if file_type.is_dir() {
                stack.push(child);
            } else if file_type.is_file() && config.matches_path(match_base, &child) {
                found.insert(child);
            }
        }
    }
    Ok(found.into_iter().collect())
}

fn materialize_one(
    converted_dir: &Path,
    root_label: Option<&str>,
    raw_path: &Path,
    config: &RootConverterConfig,
    converter_hash: &str,
    rebuild: bool,
) -> Result<Option<PathBuf>> {
    let metadata = fs::metadata(raw_path)
        .with_context(|| format!("failed to read metadata for {}", raw_path.display()))?;
    let raw_size = metadata.len();
    let raw_mtime_ns = modified_ns(&metadata);
    let raw_path_text = raw_path.to_string_lossy().into_owned();

    let key = &blake3::hash(raw_path.as_os_str().as_encoded_bytes()).to_hex()[..32];
    let materialized_path = converted_dir.join(format!("{key}.canonical.jsonl"));
    let meta_path = converted_dir.join(format!("{key}.meta.json"));

    if !rebuild
        && let Some(cached) = read_cache_meta(&meta_path)
        && cached.raw_path == raw_path_text
        && cached.raw_size == raw_size
        && cached.raw_mtime_ns == raw_mtime_ns
        && cached.converter_hash == converter_hash
    {
        if cached.skipped {
            return Ok(None);
        }
        if materialized_path.is_file() {
            return Ok(Some(materialized_path));
        }
    }

    let stdout = run_converter(raw_path, root_label, config)?;
    fs::create_dir_all(converted_dir).with_context(|| {
        format!(
            "failed to create managed converter directory {}",
            converted_dir.display()
        )
    })?;

    if stdout.is_empty() {
        let meta = CacheMeta {
            raw_path: raw_path_text,
            raw_size,
            raw_mtime_ns,
            converter_hash: converter_hash.to_owned(),
            skipped: true,
        };
        write_atomic(converted_dir, &meta_path, &serde_json::to_vec(&meta)?)?;
        return Ok(None);
    }

    validate_canonical_output(&stdout)?;
    write_atomic(converted_dir, &materialized_path, &stdout)?;
    let meta = CacheMeta {
        raw_path: raw_path_text,
        raw_size,
        raw_mtime_ns,
        converter_hash: converter_hash.to_owned(),
        skipped: false,
    };
    write_atomic(converted_dir, &meta_path, &serde_json::to_vec(&meta)?)?;
    Ok(Some(materialized_path))
}

fn run_converter(
    raw_path: &Path,
    root_label: Option<&str>,
    config: &RootConverterConfig,
) -> Result<Vec<u8>> {
    let executable = config
        .command
        .first()
        .context("converter command must not be empty")?;
    let mut command = Command::new(executable);
    command
        .args(&config.command[1..])
        .arg(raw_path)
        .env("TRACE_INDEX_SOURCE_PATH", raw_path)
        .env("TRACE_INDEX_ROOT_LABEL", root_label.unwrap_or(""))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().with_context(|| {
        format!(
            "failed to launch converter {executable:?} for {}",
            raw_path.display()
        )
    })?;

    let stdout_pipe = child
        .stdout
        .take()
        .context("converter stdout pipe unavailable")?;
    let stderr_pipe = child
        .stderr
        .take()
        .context("converter stderr pipe unavailable")?;

    let max_out = config.max_output_bytes;
    let stdout_handle = thread::spawn(move || read_bounded(stdout_pipe, max_out));
    let stderr_handle = thread::spawn(move || read_bounded(stderr_pipe, MAX_STDERR_BYTES));

    let deadline = Instant::now() + Duration::from_secs(config.timeout_secs);
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .context("failed to poll converter process")?
        {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // Do not join pipe reader threads on timeout: a grandchild process
            // inheriting stdout/stderr could keep the pipe open indefinitely.
            bail!(
                "converter {executable:?} timed out after {}s for {}",
                config.timeout_secs,
                raw_path.display()
            );
        }
        thread::sleep(Duration::from_millis(10));
    };

    let (stdout, stdout_exceeded) = stdout_handle
        .join()
        .map_err(|_| anyhow::anyhow!("converter stdout reader thread panicked"))??;
    let (stderr, _) = stderr_handle
        .join()
        .map_err(|_| anyhow::anyhow!("converter stderr reader thread panicked"))??;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr).trim().to_owned();
        if stderr_text.is_empty() {
            bail!(
                "converter {executable:?} exited with status {status} for {}",
                raw_path.display()
            );
        }
        bail!("converter {executable:?} exited with status {status}: {stderr_text}");
    }

    ensure!(
        !stdout_exceeded,
        "converter {executable:?} output exceeded converter_max_output_bytes ({max_out}) for {}",
        raw_path.display()
    );
    Ok(stdout)
}

fn read_bounded<R: std::io::Read>(mut reader: R, limit: usize) -> Result<(Vec<u8>, bool)> {
    let cap = u64::try_from(limit)
        .ok()
        .and_then(|value| value.checked_add(1))
        .unwrap_or(u64::MAX);
    let mut buffer = Vec::new();
    reader
        .by_ref()
        .take(cap)
        .read_to_end(&mut buffer)
        .context("failed to read converter pipe")?;
    let exceeded = buffer.len() > limit;
    if exceeded {
        buffer.truncate(limit);
        // Drain remaining output so the child is not stalled on SIGPIPE before exit.
        let mut sink = [0_u8; 4096];
        while reader.read(&mut sink).unwrap_or(0) > 0 {}
    }
    Ok((buffer, exceeded))
}

fn validate_canonical_output(stdout: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(stdout)
        .context("converter output must be valid UTF-8 trace-index/v1 JSONL")?;
    ensure!(
        text.ends_with('\n'),
        "converter output must end with a newline (complete JSONL records)"
    );
    let first_line = text
        .lines()
        .next()
        .context("converter output is missing the opening trace-index/v1 session header")?;
    let header: serde_json::Value = serde_json::from_str(first_line)
        .context("converter output opening line is not valid JSON")?;
    ensure!(
        canonical::is_header(&header),
        "converter output must open with a trace-index/v1 session header"
    );
    let runtime = header
        .get("runtime")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    ensure!(
        is_valid_runtime_name(runtime),
        "converter output session header has invalid runtime slug {runtime:?}"
    );
    let id = header
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    ensure!(
        !id.is_empty(),
        "converter output session header must include a non-empty id"
    );
    Ok(())
}

fn write_atomic(dir: &Path, target: &Path, bytes: &[u8]) -> Result<()> {
    let mut temporary = NamedTempFile::new_in(dir)
        .with_context(|| format!("failed to stage file in {}", dir.display()))?;
    temporary
        .as_file_mut()
        .write_all(bytes)
        .context("failed to write materialized converter output")?;
    temporary
        .as_file_mut()
        .sync_all()
        .context("failed to flush materialized converter output")?;
    temporary
        .persist(target)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to persist {}", target.display()))?;
    Ok(())
}

fn read_cache_meta(path: &Path) -> Option<CacheMeta> {
    let file = File::open(path).ok()?;
    serde_json::from_reader(file).ok()
}

fn modified_ns(metadata: &fs::Metadata) -> i128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| {
            i128::try_from(duration.as_nanos()).unwrap_or(0)
        })
}

fn converter_report(
    raw_path: &Path,
    action: &'static str,
    error: Option<String>,
) -> SourceIndexResult {
    let file_size = fs::metadata(raw_path).map_or(0, |m| m.len());
    SourceIndexResult {
        path: raw_path.to_string_lossy().into_owned(),
        adapter: "canonical".to_owned(),
        action: action.to_owned(),
        indexed_records: 0,
        indexed_items: 0,
        indexed_bytes: 0,
        file_size,
        malformed_records: 0,
        oversized_records: 0,
        incomplete_tail: false,
        error,
    }
}

/// Simple iterative glob matcher supporting `*` and `?` wildcards.
pub(crate) fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0_usize, 0_usize);
    let (mut star_p, mut star_t) = (None, 0_usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::{RootConverterConfig, glob_matches};
    use std::path::Path;

    #[test]
    fn glob_matcher_handles_wildcards_and_relative_paths() {
        assert!(glob_matches("*.json", "history.json"));
        assert!(!glob_matches("*.json", "history.jsonl"));
        assert!(glob_matches("chat-?.json", "chat-1.json"));
        assert!(!glob_matches("chat-?.json", "chat-12.json"));
        assert!(glob_matches("exports/*.json", "exports/a.json"));
        assert!(!glob_matches("exports/*.json", "other/a.json"));

        let cfg = RootConverterConfig {
            command: vec!["convert".to_owned()],
            include: vec!["*.json".to_owned(), "nested/data-*.txt".to_owned()],
            timeout_secs: 30,
            max_output_bytes: 1024,
        };
        let root = Path::new("/tmp/root");
        assert!(cfg.matches_path(root, Path::new("/tmp/root/a.json")));
        assert!(cfg.matches_path(root, Path::new("/tmp/root/sub/b.json")));
        assert!(cfg.matches_path(root, Path::new("/tmp/root/nested/data-1.txt")));
        assert!(!cfg.matches_path(root, Path::new("/tmp/root/other/data-1.txt")));
    }
}
