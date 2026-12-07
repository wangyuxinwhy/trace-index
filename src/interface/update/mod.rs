//! Explicit CLI self-update (`trace-index update`) and Option B 24h-cached
//! zero-pollution update checks.
//!
//! Security and output-contract invariants:
//! - Downloads reuse the published GitHub Releases layout (`latest`,
//!   `trace-index-v<VERSION>-<TARGET>.tar.gz`, and `.sha256`), verifying
//!   HTTPS TLS 1.2+ (unless `--allow-http` is passed for local verification),
//!   SHA-256 digest via pure-Rust FIPS 180-4, strict tar archive entry list
//!   (`LICENSE` and `trace-index`), and `--version` self-check before atomic
//!   same-directory rename.
//! - Passive update checks (Option B) NEVER run on `query`, `schema`, `docs`,
//!   `record`, `asset`, `session`, or `index sync`. They run ONLY on
//!   `index status` and `config check`, honor `TRACE_INDEX_NO_UPDATE_CHECK`,
//!   `CI`, and `config.toml` `update_check = false`, cache results for 24h,
//!   and emit a 1-line stderr notice ONLY when stderr is an interactive TTY.

pub(crate) mod agent;
mod sha256;

use std::cmp::Ordering;
use std::env;
use std::fs::{self, File};
use std::io::{self, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tempfile::{NamedTempFile, tempdir};

use crate::indexing::watch::WatchStatus;

/// Published GitHub Releases root matching `scripts/install.sh`.
pub(crate) const DEFAULT_DIST_BASE_URL: &str =
    "https://github.com/wangyuxinwhy/trace-index/releases";
/// Environment override for the release distribution root (also used by `install.sh`).
pub(crate) const DIST_BASE_URL_ENV: &str = "TRACE_INDEX_DIST_BASE_URL";
/// Opt-out environment variable disabling passive update checks.
pub(crate) const NO_UPDATE_CHECK_ENV: &str = "TRACE_INDEX_NO_UPDATE_CHECK";
/// Optional cache file path override (useful for isolated environments/tests).
const UPDATE_CACHE_ENV: &str = "TRACE_INDEX_UPDATE_CACHE";
/// Optional local-testing override permitting plain HTTP for cached passive checks.
const ALLOW_HTTP_ENV: &str = "TRACE_INDEX_ALLOW_HTTP";
/// 24-hour TTL for passive update checks.
const CACHE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Compact update availability notice attached to `index status` and `config check`
/// only when a newer release is known.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateNotice {
    pub current_version: String,
    pub latest_version: String,
    pub command: String,
}

/// Detected installation origin for the currently running binary.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InstallMethod {
    PrebuiltBinary,
    Cargo,
    Homebrew,
}

/// Machine-readable report returned by `trace-index update`.
#[derive(Debug, Serialize)]
pub(crate) struct UpdateReport {
    pub(crate) status: &'static str,
    pub(crate) current_version: String,
    pub(crate) target_version: String,
    pub(crate) update_available: bool,
    pub(crate) install_method: InstallMethod,
    pub(crate) executable: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) release_target: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sha256: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) hints: Vec<String>,
}

/// Options accepted by `trace-index update`.
#[derive(Debug, Clone)]
pub(crate) struct UpdateOptions {
    pub(crate) check: bool,
    pub(crate) version: Option<String>,
    pub(crate) force: bool,
    pub(crate) base_url: Option<String>,
    pub(crate) allow_http: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedUpdateCheck {
    checked_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_version: Option<String>,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    capabilities_checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest: Option<agent::Manifest>,
}

impl CachedUpdateCheck {
    fn matches_source(&self, base_url: &str) -> bool {
        self.base_url == base_url || (self.base_url.is_empty() && base_url == DEFAULT_DIST_BASE_URL)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Semver {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

impl Ord for Semver {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(left), Some(right)) => left.cmp(right),
            })
    }
}

impl PartialOrd for Semver {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Returns whether passive update checking is disabled by environment variables
/// or explicit configuration.
pub(crate) fn update_check_disabled(config_enabled: bool) -> bool {
    if !config_enabled {
        return true;
    }
    if env_flag_truthy(NO_UPDATE_CHECK_ENV) {
        return true;
    }
    env_flag_truthy("CI")
}

/// Performs an Option B 24h-cached best-effort update check (never fails the caller).
///
/// Only called by `index status` and `config check`; NEVER called by `query`,
/// `schema`, `docs`, `record`, `asset`, `session`, or `index sync`.
pub(crate) fn maybe_check_cached_update(config_enabled: bool) -> Option<UpdateNotice> {
    if update_check_disabled(config_enabled) {
        return None;
    }
    let now_ms = now_epoch_ms();
    let base_url = resolve_base_url(None).ok()?;
    let cache_path = resolve_cache_path()?;
    let cached = read_cache(&cache_path).filter(|entry| entry.matches_source(&base_url));

    let latest = match cached {
        Some(entry) if now_ms.saturating_sub(entry.checked_at_ms) < CACHE_TTL_MS => {
            entry.latest_version
        }
        previous => {
            let allow_http = env_flag_truthy(ALLOW_HTTP_ENV);
            validate_base_url(&base_url, allow_http).ok()?;
            let fetched = fetch_latest_version(&base_url, allow_http, 1, 2).ok();
            let latest_version = fetched.or_else(|| previous.and_then(|p| p.latest_version));
            let _ = write_cache(
                &cache_path,
                &CachedUpdateCheck {
                    checked_at_ms: now_ms,
                    latest_version: latest_version.clone(),
                    base_url,
                    capabilities_checked: false,
                    manifest: None,
                },
            );
            latest_version
        }
    }?;

    if is_newer_version(CURRENT_VERSION, &latest) {
        Some(UpdateNotice {
            current_version: CURRENT_VERSION.to_owned(),
            latest_version: latest,
            command: "trace-index update".to_owned(),
        })
    } else {
        None
    }
}

/// Emits a single-line update hint on stderr ONLY when stderr is an interactive TTY.
pub(crate) fn emit_tty_notice_if_interactive(notice: &UpdateNotice) {
    if std::io::stderr().is_terminal() {
        let _ = writeln!(
            std::io::stderr(),
            "notice: trace-index {} is available (current {}); run '{}' (disable with {}=1)",
            notice.latest_version,
            notice.current_version,
            notice.command,
            NO_UPDATE_CHECK_ENV
        );
    }
}

/// Executes explicit `trace-index update [--check] [--version ...] [--force]`.
///
/// # Errors
///
/// Returns an error if version resolution, download, SHA-256 verification,
/// archive validation, `--version` self-check, or atomic binary replacement fails.
pub(crate) fn run_update(
    options: &UpdateOptions,
    watch_status: Option<&WatchStatus>,
) -> Result<UpdateReport> {
    let base_url = resolve_base_url(options.base_url.as_deref())?;
    validate_base_url(&base_url, options.allow_http)?;

    let raw_exe = env::current_exe().context("failed to locate current trace-index executable")?;
    let exe_path = fs::canonicalize(&raw_exe).unwrap_or_else(|_| raw_exe.clone());
    let install_method = detect_install_method_paths(&raw_exe, &exe_path);
    let release_target = current_release_target();

    let target_version = if let Some(raw) = options.version.as_deref() {
        normalize_release_version(raw)?
    } else {
        let latest = fetch_latest_version(&base_url, options.allow_http, 10, 30)?;
        record_cached_version(&base_url, &latest);
        latest
    };

    let update_available = is_newer_version(CURRENT_VERSION, &target_version);

    if options.check {
        return Ok(build_check_report(
            target_version,
            update_available,
            install_method,
            exe_path,
            release_target,
        ));
    }

    let already_current_or_newer =
        (options.version.is_none() && !update_available) || CURRENT_VERSION == target_version;
    if already_current_or_newer && !options.force {
        return Ok(UpdateReport {
            status: "up_to_date",
            current_version: CURRENT_VERSION.to_owned(),
            target_version,
            update_available: false,
            install_method,
            executable: exe_path,
            release_target,
            sha256: None,
            hints: Vec::new(),
        });
    }

    if install_method != InstallMethod::PrebuiltBinary && !options.force {
        return Ok(build_manual_upgrade_report(
            &target_version,
            update_available,
            install_method,
            exe_path,
            release_target,
        ));
    }

    let target = release_target.ok_or_else(|| {
        anyhow!(
            "no prebuilt release archive is published for this platform ({}/{}); \
             upgrade with `cargo install trace-index --version {target_version} --locked`",
            env::consts::OS,
            env::consts::ARCH
        )
    })?;

    let sha256 = download_verify_and_replace(
        &base_url,
        options.allow_http,
        &target_version,
        target,
        &exe_path,
    )?;

    Ok(UpdateReport {
        status: "updated",
        current_version: CURRENT_VERSION.to_owned(),
        target_version,
        update_available,
        install_method,
        executable: exe_path,
        release_target: Some(target),
        sha256: Some(sha256),
        hints: post_update_hints(watch_status),
    })
}

fn record_cached_version(base_url: &str, version: &str) {
    if let Some(cache_path) = resolve_cache_path() {
        let _ = write_cache(
            &cache_path,
            &CachedUpdateCheck {
                checked_at_ms: now_epoch_ms(),
                latest_version: Some(version.to_owned()),
                base_url: base_url.to_owned(),
                capabilities_checked: false,
                manifest: None,
            },
        );
    }
}

fn post_update_hints(watch_status: Option<&WatchStatus>) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(watch) = watch_status
        && (watch.active || watch.service_installed)
    {
        hints.push(
            "background `index watch` is active or installed; run `trace-index index watch install` \
             to reload the watcher with the updated binary"
                .to_owned(),
        );
    }
    hints.push(
        "if you keep an external agent skill copy, refresh it with `trace-index docs get skill`"
            .to_owned(),
    );
    hints
}

fn build_check_report(
    target_version: String,
    update_available: bool,
    install_method: InstallMethod,
    exe_path: PathBuf,
    release_target: Option<&'static str>,
) -> UpdateReport {
    let mut hints = Vec::new();
    if update_available {
        match install_method {
            InstallMethod::PrebuiltBinary => {
                hints.push("run `trace-index update` to download, verify, and install".to_owned());
            }
            InstallMethod::Cargo => {
                hints.push(format!(
                    "installed via Cargo; run `cargo install trace-index --version {target_version} --locked` (or `trace-index update --force`)"
                ));
            }
            InstallMethod::Homebrew => {
                hints.push(
                    "installed via Homebrew; upgrade through Homebrew (or pass `trace-index update --force`)"
                        .to_owned(),
                );
            }
        }
    }
    UpdateReport {
        status: if update_available {
            "update_available"
        } else {
            "up_to_date"
        },
        current_version: CURRENT_VERSION.to_owned(),
        target_version,
        update_available,
        install_method,
        executable: exe_path,
        release_target,
        sha256: None,
        hints,
    }
}

fn build_manual_upgrade_report(
    target_version: &str,
    update_available: bool,
    install_method: InstallMethod,
    exe_path: PathBuf,
    release_target: Option<&'static str>,
) -> UpdateReport {
    let hint = match install_method {
        InstallMethod::Cargo => format!(
            "binary is located in a Cargo bin directory; run `cargo install trace-index --version {target_version} --locked`, \
             or re-run `trace-index update --force` to replace it with a prebuilt release"
        ),
        InstallMethod::Homebrew => "binary is located in a Homebrew prefix; upgrade via Homebrew, \
             or re-run `trace-index update --force` to replace it with a prebuilt release"
            .to_owned(),
        InstallMethod::PrebuiltBinary => unreachable!(),
    };
    UpdateReport {
        status: "manual_upgrade_required",
        current_version: CURRENT_VERSION.to_owned(),
        target_version: target_version.to_owned(),
        update_available,
        install_method,
        executable: exe_path,
        release_target,
        sha256: None,
        hints: vec![hint],
    }
}

fn download_verify_and_replace(
    base_url: &str,
    allow_http: bool,
    version: &str,
    target: &str,
    exe_path: &Path,
) -> Result<String> {
    let staging = tempdir().context("failed to create temporary update directory")?;
    let archive_name = format!("trace-index-v{version}-{target}.tar.gz");
    let archive_url = format!("{base_url}/download/v{version}/{archive_name}");
    let checksum_url = format!("{archive_url}.sha256");

    let archive_path = staging.path().join(&archive_name);
    let checksum_path = staging.path().join(format!("{archive_name}.sha256"));

    curl_download(&archive_url, &archive_path, allow_http, 10, 120, None)
        .with_context(|| format!("failed to download release archive {archive_url}"))?;
    curl_download(&checksum_url, &checksum_path, allow_http, 10, 30, None)
        .with_context(|| format!("failed to download checksum {checksum_url}"))?;

    let checksum_text =
        fs::read_to_string(&checksum_path).context("failed to read downloaded checksum file")?;
    let expected_hash = parse_checksum_line(&checksum_text, &archive_name)?;
    let actual_hash =
        sha256::sha256_file_hex(&archive_path).context("failed to hash downloaded archive")?;
    if actual_hash != expected_hash {
        bail!("SHA-256 mismatch for {archive_name}: expected {expected_hash}, got {actual_hash}");
    }

    validate_tar_entries(&archive_path)?;
    extract_tar_archive(&archive_path, staging.path())?;

    let extracted_license = staging.path().join("LICENSE");
    let extracted_bin = staging.path().join("trace-index");
    let license_meta = fs::symlink_metadata(&extracted_license)
        .context("release archive did not contain a regular `LICENSE` file")?;
    if !license_meta.file_type().is_file() {
        bail!("release archive `LICENSE` entry is not a regular file");
    }
    let bin_meta = fs::symlink_metadata(&extracted_bin)
        .context("release archive did not contain a regular `trace-index` executable")?;
    if !bin_meta.file_type().is_file() {
        bail!("release archive `trace-index` entry is not a regular file (symlinks are rejected)");
    }
    verify_extracted_version(&extracted_bin, version)?;
    atomic_replace_executable(&extracted_bin, exe_path)?;
    Ok(actual_hash)
}

fn parse_checksum_line(contents: &str, expected_filename: &str) -> Result<String> {
    let line = contents
        .lines()
        .next()
        .ok_or_else(|| anyhow!("checksum file is empty"))?;
    let mut parts = line.split_whitespace();
    let hash = parts
        .next()
        .ok_or_else(|| anyhow!("checksum file missing SHA-256 digest"))?;
    let name = parts
        .next()
        .ok_or_else(|| anyhow!("checksum file missing archive filename"))?;
    if name != expected_filename {
        bail!("checksum names {name}, expected {expected_filename}");
    }
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("checksum is not a valid 64-character SHA-256 hex digest");
    }
    Ok(hash.to_ascii_lowercase())
}

fn validate_tar_entries(archive_path: &Path) -> Result<()> {
    let output = Command::new("tar")
        .arg("-tzf")
        .arg(archive_path)
        .output()
        .context("failed to invoke `tar` to inspect release archive")?;
    if !output.status.success() {
        bail!(
            "failed to list release archive entries: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let mut entries: Vec<String> = String::from_utf8(output.stdout)
        .context("release archive listing is not valid UTF-8")?
        .lines()
        .map(ToOwned::to_owned)
        .collect();
    entries.sort();
    if entries != ["LICENSE", "trace-index"] {
        bail!(
            "release archive contains unexpected entries: {entries:?} (expected [\"LICENSE\", \"trace-index\"])"
        );
    }
    Ok(())
}

fn extract_tar_archive(archive_path: &Path, dest: &Path) -> Result<()> {
    let output = Command::new("tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(dest)
        .arg("LICENSE")
        .arg("trace-index")
        .output()
        .context("failed to invoke `tar` to extract release archive")?;
    if !output.status.success() {
        bail!(
            "failed to extract release archive: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn verify_extracted_version(binary_path: &Path, expected_version: &str) -> Result<()> {
    set_executable_permissions(binary_path)?;
    let output = Command::new(binary_path)
        .arg("--version")
        .output()
        .with_context(|| {
            format!(
                "failed to execute downloaded binary {} --version",
                binary_path.display()
            )
        })?;
    if !output.status.success() {
        bail!(
            "downloaded binary --version exited with status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let reported = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let expected = format!("trace-index {expected_version}");
    if reported != expected {
        bail!("downloaded binary reports '{reported}', expected '{expected}'");
    }
    Ok(())
}

fn atomic_replace_executable(new_binary: &Path, dest_exe: &Path) -> Result<()> {
    let parent = dest_exe.parent().ok_or_else(|| {
        anyhow!(
            "executable path has no parent directory: {}",
            dest_exe.display()
        )
    })?;
    let mut temp = NamedTempFile::new_in(parent).with_context(|| {
        format!(
            "failed to create staging file in {} (check write permissions)",
            parent.display()
        )
    })?;
    let mut src = File::open(new_binary)
        .with_context(|| format!("failed to open extracted binary {}", new_binary.display()))?;
    io::copy(&mut src, temp.as_file_mut())
        .with_context(|| format!("failed to stage updated binary into {}", parent.display()))?;
    temp.as_file()
        .sync_all()
        .context("failed to flush staged binary to disk")?;
    set_executable_permissions(temp.path())?;
    temp.persist(dest_exe).map_err(|err| {
        anyhow!(
            "failed to atomically replace executable {}: {}",
            dest_exe.display(),
            err.error
        )
    })?;
    Ok(())
}

#[cfg(unix)]
fn set_executable_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .with_context(|| format!("failed to set executable permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn set_executable_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

fn fetch_latest_version(
    base_url: &str,
    allow_http: bool,
    connect_timeout_secs: u64,
    max_time_secs: u64,
) -> Result<String> {
    let url = format!("{base_url}/latest/download/latest");
    let dir = tempdir().context("failed to create temp dir for version check")?;
    let out = dir.path().join("latest");
    curl_download(
        &url,
        &out,
        allow_http,
        connect_timeout_secs,
        max_time_secs,
        None,
    )?;
    let raw = fs::read_to_string(&out).context("failed to read latest version response")?;
    normalize_release_version(&raw)
}

fn curl_download(
    url: &str,
    output_path: &Path,
    allow_http: bool,
    connect_timeout_secs: u64,
    max_time_secs: u64,
    max_bytes: Option<u64>,
) -> Result<()> {
    let mut cmd = Command::new("curl");
    if allow_http {
        cmd.args(["--proto", "=http,https", "--proto-redir", "=http,https"]);
    } else {
        cmd.args(["--proto", "=https", "--proto-redir", "=https", "--tlsv1.2"]);
    }
    if let Some(max_bytes) = max_bytes {
        cmd.args(["--max-filesize", &max_bytes.to_string()]);
    }
    let output = cmd
        .args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--connect-timeout",
            &connect_timeout_secs.to_string(),
            "--max-time",
            &max_time_secs.to_string(),
            "--output",
        ])
        .arg(output_path)
        .arg("--")
        .arg(url)
        .output()
        .context("failed to invoke `curl` (curl is required for trace-index update)")?;
    if !output.status.success() {
        bail!(
            "curl failed for {url}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn resolve_base_url(cli_override: Option<&str>) -> Result<String> {
    let raw = if let Some(url) = cli_override {
        url.to_owned()
    } else if let Ok(env_url) = env::var(DIST_BASE_URL_ENV) {
        if env_url.trim().is_empty() {
            bail!("{DIST_BASE_URL_ENV} is set but empty");
        }
        env_url
    } else {
        DEFAULT_DIST_BASE_URL.to_owned()
    };
    Ok(raw.trim().trim_end_matches('/').to_owned())
}

fn validate_base_url(base_url: &str, allow_http: bool) -> Result<()> {
    if base_url.starts_with("https://") {
        return Ok(());
    }
    if base_url.starts_with("http://") {
        if allow_http {
            return Ok(());
        }
        bail!(
            "plain HTTP distribution URL requires --allow-http (intended only for local testing)"
        );
    }
    bail!("distribution base URL must use HTTPS: {base_url}");
}

fn normalize_release_version(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if parse_semver(stripped).is_none() {
        bail!("invalid release version: {raw:?}");
    }
    Ok(stripped.to_owned())
}

fn parse_semver(raw: &str) -> Option<Semver> {
    let cleaned = raw.trim();
    let (core, pre) = match cleaned.split_once('-') {
        Some((c, p)) => {
            if !is_valid_prerelease(p) {
                return None;
            }
            (c, Some(p.to_owned()))
        }
        None => (cleaned, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Semver {
        major,
        minor,
        patch,
        pre,
    })
}

/// Validates a `SemVer` 2.0.0 prerelease identifier (dot-separated non-empty ASCII
/// `[0-9A-Za-z-]+` tokens), rejecting path separators, `..`, whitespace, and
/// terminal control characters.
fn is_valid_prerelease(pre: &str) -> bool {
    !pre.is_empty()
        && pre.split('.').all(|ident| {
            !ident.is_empty()
                && ident
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

pub(crate) fn is_newer_version(current: &str, candidate: &str) -> bool {
    let cur_clean = current.trim();
    let cand_clean = candidate.trim();
    let cur_s = cur_clean.strip_prefix('v').unwrap_or(cur_clean);
    let cand_s = cand_clean.strip_prefix('v').unwrap_or(cand_clean);
    match (parse_semver(cur_s), parse_semver(cand_s)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

pub(crate) fn current_release_target() -> Option<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        _ => None,
    }
}

fn detect_install_method_paths(raw_path: &Path, canonical_path: &Path) -> InstallMethod {
    let raw = detect_install_method(raw_path);
    if raw != InstallMethod::PrebuiltBinary {
        return raw;
    }
    detect_install_method(canonical_path)
}

pub(crate) fn detect_install_method(exe_path: &Path) -> InstallMethod {
    let normalized = exe_path.to_string_lossy();
    if normalized.contains("/.cargo/bin/") {
        return InstallMethod::Cargo;
    }
    if let Ok(cargo_home) = env::var("CARGO_HOME")
        && !cargo_home.is_empty()
    {
        let cargo_bin = PathBuf::from(cargo_home).join("bin");
        if exe_path.starts_with(&cargo_bin) {
            return InstallMethod::Cargo;
        }
    }
    if normalized.starts_with("/opt/homebrew/")
        || normalized.starts_with("/usr/local/Cellar/")
        || normalized.contains("/Cellar/trace-index/")
        || normalized.contains("/.linuxbrew/")
    {
        return InstallMethod::Homebrew;
    }
    InstallMethod::PrebuiltBinary
}

fn resolve_cache_path() -> Option<PathBuf> {
    if let Ok(override_path) = env::var(UPDATE_CACHE_ENV)
        && !override_path.trim().is_empty()
    {
        return Some(PathBuf::from(override_path));
    }
    if let Ok(xdg_cache) = env::var("XDG_CACHE_HOME")
        && !xdg_cache.trim().is_empty()
    {
        return Some(
            PathBuf::from(xdg_cache)
                .join("trace-index")
                .join("update-check.json"),
        );
    }
    env::var_os("HOME").map(|home| {
        PathBuf::from(home)
            .join(".cache")
            .join("trace-index")
            .join("update-check.json")
    })
}

fn read_cache(path: &Path) -> Option<CachedUpdateCheck> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_cache(path: &Path, entry: &impl Serialize) -> Result<()> {
    let parent = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => {
            fs::create_dir_all(dir)?;
            dir
        }
        _ => Path::new("."),
    };
    let body = serde_json::to_string(entry)?;
    let mut temp = NamedTempFile::new_in(parent)?;
    temp.write_all(body.as_bytes())?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn env_flag_truthy(name: &str) -> bool {
    env::var(name).ok().is_some_and(|val| {
        let lower = val.trim().to_ascii_lowercase();
        !lower.is_empty() && !matches!(lower.as_str(), "0" | "false" | "no" | "off")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering_handles_multi_digit_and_prerelease() {
        assert!(is_newer_version("0.6.1", "0.6.2"));
        assert!(is_newer_version("0.6.2", "0.6.10"));
        assert!(is_newer_version("0.6.1", "0.7.0"));
        assert!(is_newer_version("0.7.0-rc.1", "0.7.0"));
        assert!(!is_newer_version("0.7.0", "0.7.0"));
        assert!(!is_newer_version("0.7.0", "0.6.9"));
        assert!(!is_newer_version("0.7.0", "0.7.0-rc.1"));
        assert_eq!(
            normalize_release_version("v0.7.0\n").expect("valid"),
            "0.7.0"
        );
        assert!(normalize_release_version("not-a-version").is_err());
    }

    #[test]
    fn checksum_parser_validates_filename_and_hex_digest() {
        let digest = "a".repeat(64);
        let line = format!("{digest}  trace-index-v0.7.0-aarch64-apple-darwin.tar.gz\n");
        assert_eq!(
            parse_checksum_line(&line, "trace-index-v0.7.0-aarch64-apple-darwin.tar.gz")
                .expect("valid checksum"),
            digest
        );
        assert!(
            parse_checksum_line(&line, "other-archive.tar.gz")
                .expect_err("wrong filename must fail")
                .to_string()
                .contains("expected other-archive.tar.gz")
        );
        assert!(
            parse_checksum_line(
                "deadbeef  trace-index-v0.7.0-aarch64-apple-darwin.tar.gz",
                "trace-index-v0.7.0-aarch64-apple-darwin.tar.gz"
            )
            .is_err()
        );
    }

    #[test]
    fn detect_install_method_distinguishes_cargo_homebrew_and_prebuilt() {
        assert_eq!(
            detect_install_method(Path::new("/Users/dev/.cargo/bin/trace-index")),
            InstallMethod::Cargo
        );
        assert_eq!(
            detect_install_method(Path::new(
                "/opt/homebrew/Cellar/trace-index/0.6.1/bin/trace-index"
            )),
            InstallMethod::Homebrew
        );
        assert_eq!(
            detect_install_method(Path::new("/Users/dev/.local/bin/trace-index")),
            InstallMethod::PrebuiltBinary
        );
        assert_eq!(
            detect_install_method_paths(
                Path::new("/usr/local/bin/trace-index"),
                Path::new("/usr/local/Cellar/trace-index/0.6.1/bin/trace-index")
            ),
            InstallMethod::Homebrew
        );
        assert_eq!(
            detect_install_method(Path::new("/home/linuxbrew/.linuxbrew/bin/trace-index")),
            InstallMethod::Homebrew
        );
    }

    #[test]
    fn normalize_release_version_rejects_traversal_and_control_chars() {
        assert_eq!(
            normalize_release_version("v0.7.0-rc.1").expect("valid prerelease"),
            "0.7.0-rc.1"
        );
        for bad in [
            "vv0.7.0",
            "0.7.0-../../../../tmp/evil",
            "0.7.0-rc.1\x1b[31m",
            "0.7.0-rc..1",
            "0.7.0-",
            "0.7.0-rc/1",
        ] {
            assert!(
                normalize_release_version(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn validate_base_url_enforces_https_unless_allow_http() {
        assert!(validate_base_url("https://github.com/org/repo/releases", false).is_ok());
        assert!(validate_base_url("http://127.0.0.1:8080/releases", false).is_err());
        assert!(validate_base_url("http://127.0.0.1:8080/releases", true).is_ok());
        assert!(validate_base_url("file:///tmp/releases", true).is_err());
    }
}
