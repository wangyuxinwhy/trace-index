//! Cached release capability matching and acknowledgement for Agent entry points.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;

use super::{
    CURRENT_VERSION, DEFAULT_DIST_BASE_URL, InstallMethod, curl_download, current_release_target,
    detect_install_method_paths, is_newer_version, normalize_release_version, now_epoch_ms,
    parse_semver, resolve_base_url, resolve_cache_path, update_check_disabled, validate_base_url,
    write_cache,
};
use crate::ingest::source::is_trace_file;
use crate::interface::capabilities::{Capabilities, valid_id};

pub(crate) const CAPABILITY_ID: &str = "agent-update-notices";

const CACHE_TTL_MS: u64 = 60 * 60 * 1000;
const RETRY_TTL_MS: u64 = 5 * 60 * 1000;
const CLAIM_TTL_MS: u64 = 5 * 60 * 1000;
const MANIFEST_MAX_BYTES: u64 = 512 * 1024;
const MAX_TRACE_ENTRIES: usize = 1024;
const MAX_TRACE_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Audience {
    All,
    Runtime,
    OnRequest,
}

#[derive(Debug, Deserialize, Serialize)]
struct ReleaseChange {
    capability_id: String,
    introduced_in: String,
    audience: Audience,
    summary: String,
    runtime: Option<String>,
    #[serde(default)]
    trace_roots: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Artifact {
    target: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct Manifest {
    schema_version: u32,
    version: String,
    artifacts: Vec<Artifact>,
    capabilities: Option<Capabilities>,
    #[serde(default)]
    capability_versions: BTreeMap<String, String>,
    #[serde(default)]
    changes: Vec<ReleaseChange>,
}

#[derive(Debug, Deserialize, Serialize)]
struct CachedManifest {
    checked_at_ms: u64,
    manifest: Option<Manifest>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum MatchReason {
    GeneralUpdate,
    LocalTrace,
    RequestedRuntime,
    RequestedCapability,
}

#[derive(Debug, Serialize)]
struct MatchedCapability {
    capability_id: String,
    introduced_in: String,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime: Option<String>,
    reason: MatchReason,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum RequirementKind {
    Capability,
    Runtime,
}

impl RequirementKind {
    fn supported(&self, inventory: &Capabilities, id: &str) -> bool {
        match self {
            Self::Capability => inventory.has_capability(id),
            Self::Runtime => inventory.has_runtime(id),
        }
    }
}

#[derive(Debug, Serialize)]
struct RequestedSupport<'a> {
    kind: RequirementKind,
    id: &'a str,
    installed: bool,
    latest_release: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_verified_release: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct AgentUpdateReport<'a> {
    status: &'static str,
    current_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_version: Option<String>,
    should_notify: bool,
    runtime_discovery_incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    recommended_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upgrade_command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    requested_support: Vec<RequestedSupport<'a>>,
    changes: Vec<MatchedCapability>,
}

pub(crate) struct AgentUpdateOptions<'a> {
    pub(crate) base_url: Option<&'a str>,
    pub(crate) allow_http: bool,
    pub(crate) refresh: bool,
    pub(crate) capability: Option<&'a str>,
    pub(crate) runtime: Option<&'a str>,
    pub(crate) config_enabled: bool,
}

fn report<'a>(options: &AgentUpdateOptions<'a>, installed: &Capabilities) -> AgentUpdateReport<'a> {
    let requested_support = [
        (RequirementKind::Capability, options.capability),
        (RequirementKind::Runtime, options.runtime),
    ]
    .into_iter()
    .filter_map(|(kind, id)| {
        let id = id?;
        Some(RequestedSupport {
            installed: kind.supported(installed, id),
            kind,
            id,
            latest_release: None,
            first_verified_release: None,
        })
    })
    .collect();
    AgentUpdateReport {
        status: "unavailable",
        current_version: CURRENT_VERSION,
        latest_version: None,
        should_notify: false,
        runtime_discovery_incomplete: false,
        recommended_version: None,
        upgrade_command: None,
        requested_support,
        changes: Vec::new(),
    }
}

pub(crate) fn check<'a>(options: &AgentUpdateOptions<'a>) -> Result<AgentUpdateReport<'a>> {
    let installed = Capabilities::installed();
    let mut result = report(options, &installed);
    if update_check_disabled(options.config_enabled) {
        result.status = "disabled";
        return Ok(result);
    }
    for id in [options.capability, options.runtime].into_iter().flatten() {
        ensure!(valid_id(id), "invalid capability or Runtime ID: {id:?}");
    }
    let base_url = resolve_base_url(options.base_url)?;
    validate_base_url(&base_url, options.allow_http)?;
    let Some(manifest) = cached_manifest(&base_url, options.allow_http, options.refresh) else {
        return Ok(result);
    };
    result.latest_version = Some(manifest.version.clone());
    result.status = "up_to_date";
    if let Some(inventory) = &manifest.capabilities {
        for support in &mut result.requested_support {
            support.latest_release = Some(support.kind.supported(inventory, support.id));
            support.first_verified_release = manifest.capability_versions.get(support.id).cloned();
        }
    }
    if !is_newer_version(CURRENT_VERSION, &manifest.version) {
        return Ok(result);
    }
    let Some(published) = &manifest.capabilities else {
        result.status = "capabilities_unavailable";
        return Ok(result);
    };
    let running = env::current_exe().context("failed to locate current executable")?;
    let executable = running.canonicalize().unwrap_or_else(|_| running.clone());
    let install_method = detect_install_method_paths(&running, &executable);
    (result.changes, result.runtime_discovery_incomplete) =
        match_capabilities(&manifest.changes, options, &installed, published);
    let task_can_upgrade = if result.requested_support.is_empty() {
        !result.changes.is_empty()
    } else {
        result.requested_support.iter().any(|item| !item.installed)
            && result
                .requested_support
                .iter()
                .all(|item| item.latest_release == Some(true))
    };
    if task_can_upgrade {
        recommend_upgrade(&mut result, &manifest, install_method, &base_url);
    }
    result.status = if result.changes.is_empty() {
        if result.recommended_version.is_some() {
            "upgrade_available"
        } else if result.runtime_discovery_incomplete {
            "runtime_discovery_incomplete"
        } else {
            "no_matching_changes"
        }
    } else {
        result.should_notify = notice_path(&base_url, &executable, &manifest.version)
            .is_some_and(|path| notice_available(&path).unwrap_or(false));
        "matching_changes"
    };
    Ok(result)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum NoticeState {
    Claimed { token: String, expires_at_ms: u64 },
    Acknowledged { token: String },
}

#[derive(Debug, Serialize)]
pub(crate) struct Claim {
    claimed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    claim_token: Option<String>,
}

/// Acquire the right to show a notice. A crashed caller's claim expires.
pub(crate) fn claim(version: &str, base_url: Option<&str>, allow_http: bool) -> Result<Claim> {
    let (_, path) = notice_location(version, base_url, allow_http)?;
    let _lock = lock_notice(&path)?;
    if !notice_available(&path)? {
        return Ok(Claim {
            claimed: false,
            claim_token: None,
        });
    }
    let now = now_epoch_ms();
    let token = format!("{now}-{}", process::id());
    write_cache(
        &path,
        &NoticeState::Claimed {
            token: token.clone(),
            expires_at_ms: now + CLAIM_TTL_MS,
        },
    )?;
    Ok(Claim {
        claimed: true,
        claim_token: Some(token),
    })
}

#[derive(Debug, Serialize)]
pub(crate) struct Acknowledgement {
    acknowledged_version: String,
}

/// Record display of one release for this executable and distribution.
pub(crate) fn acknowledge(
    version: &str,
    claim_token: &str,
    base_url: Option<&str>,
    allow_http: bool,
) -> Result<Acknowledgement> {
    let (version, path) = notice_location(version, base_url, allow_http)?;
    let _lock = lock_notice(&path)?;
    match read_notice(&path)? {
        Some(NoticeState::Claimed { token, .. }) if token == claim_token => {
            write_cache(&path, &NoticeState::Acknowledged { token })?;
        }
        Some(NoticeState::Acknowledged { token }) if token == claim_token => {}
        _ => anyhow::bail!("no matching notice claim for release {version}"),
    }
    Ok(Acknowledgement {
        acknowledged_version: version,
    })
}

fn notice_location(
    version: &str,
    base_url: Option<&str>,
    allow_http: bool,
) -> Result<(String, PathBuf)> {
    let version = normalize_release_version(version)?;
    let base_url = resolve_base_url(base_url)?;
    validate_base_url(&base_url, allow_http)?;
    let running = env::current_exe().context("failed to locate current executable")?;
    let executable = running.canonicalize().unwrap_or(running);
    let path = notice_path(&base_url, &executable, &version)
        .context("cannot resolve the Trace Index update cache directory")?;
    Ok((version, path))
}

fn lock_notice(path: &Path) -> Result<File> {
    let directory = path.parent().context("notice path has no parent")?;
    fs::create_dir_all(directory)?;
    // Keep the lock on a separate file so atomic replacement of state keeps the same lock.
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn read_notice(path: &Path) -> Result<Option<NoticeState>> {
    match fs::read(path) {
        Ok(raw) => Ok(Some(serde_json::from_slice(&raw)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn notice_available(path: &Path) -> Result<bool> {
    Ok(match read_notice(path)? {
        None => true,
        Some(NoticeState::Claimed { expires_at_ms, .. }) => expires_at_ms <= now_epoch_ms(),
        Some(NoticeState::Acknowledged { .. }) => false,
    })
}

fn notice_path(base_url: &str, executable: &Path, version: &str) -> Option<PathBuf> {
    let distribution = blake3::hash(base_url.as_bytes()).to_hex();
    let executable = blake3::hash(executable.as_os_str().as_encoded_bytes()).to_hex();
    Some(
        resolve_cache_path()?
            .with_extension("agent-notices")
            .join(distribution.as_str())
            .join(executable.as_str())
            .join(format!("{version}.json")),
    )
}

fn cached_manifest(base_url: &str, allow_http: bool, refresh: bool) -> Option<Manifest> {
    let distribution = blake3::hash(base_url.as_bytes()).to_hex();
    let path = resolve_cache_path().map(|path| {
        path.with_extension("agent-manifests")
            .join(format!("{distribution}.json"))
    });
    if !refresh
        && let Some(cached) = path
            .as_ref()
            .and_then(|path| fs::read(path).ok())
            .and_then(|raw| serde_json::from_slice::<CachedManifest>(&raw).ok())
    {
        let ttl = if cached.manifest.is_some() {
            CACHE_TTL_MS
        } else {
            RETRY_TTL_MS
        };
        if now_epoch_ms().saturating_sub(cached.checked_at_ms) < ttl {
            return cached.manifest.filter(valid_manifest);
        }
    }

    let cached = CachedManifest {
        checked_at_ms: now_epoch_ms(),
        manifest: fetch_manifest(base_url, allow_http).filter(valid_manifest),
    };
    if let Some(path) = path {
        let _ = write_cache(&path, &cached);
    }
    cached.manifest
}

fn fetch_manifest(base_url: &str, allow_http: bool) -> Option<Manifest> {
    let staging = tempdir().ok()?;
    let path = staging.path().join("manifest.json");
    curl_download(
        &format!("{base_url}/latest/download/manifest.json"),
        &path,
        allow_http,
        1,
        2,
        Some(MANIFEST_MAX_BYTES),
    )
    .ok()?;
    let raw = fs::read(path).ok()?;
    if raw.len() as u64 > MANIFEST_MAX_BYTES {
        return None;
    }
    serde_json::from_slice(&raw).ok()
}

fn valid_manifest(manifest: &Manifest) -> bool {
    if manifest.schema_version != 1
        || !valid_release_version(&manifest.version)
        || manifest.changes.len() > 512
        || manifest
            .capabilities
            .as_ref()
            .is_some_and(|inventory| !inventory.valid())
        || manifest.capability_versions.iter().any(|(id, version)| {
            !valid_id(id)
                || !valid_release_version(version)
                || is_newer_version(&manifest.version, version)
        })
    {
        return false;
    }
    let mut ids = HashSet::new();
    for change in &manifest.changes {
        let audience_valid = match change.audience {
            Audience::Runtime => {
                change.runtime.as_deref().is_some_and(valid_id)
                    && change.trace_roots.len() <= 4
                    && change.trace_roots.iter().all(|path| valid_trace_root(path))
            }
            Audience::All | Audience::OnRequest => {
                change.runtime.is_none() && change.trace_roots.is_empty()
            }
        };
        if !valid_id(&change.capability_id)
            || !ids.insert(&change.capability_id)
            || !valid_release_version(&change.introduced_in)
            || is_newer_version(&manifest.version, &change.introduced_in)
            || change.summary.trim().is_empty()
            || change.summary.chars().count() > 200
            || change.summary.chars().any(char::is_control)
            || !audience_valid
        {
            return false;
        }
    }
    true
}

fn valid_release_version(version: &str) -> bool {
    parse_semver(version).is_some()
        && version.split('.').count() == 3
        && version.split('.').all(|part| {
            !part.is_empty()
                && (part == "0" || !part.starts_with('0'))
                && part.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn valid_trace_root(path: &str) -> bool {
    let valid_component = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    let Some((directory, nested)) = path.strip_prefix('.').and_then(|path| path.split_once('/'))
    else {
        return false;
    };
    path.len() <= 128 && valid_component(directory) && nested.split('/').all(valid_component)
}

fn recommend_upgrade(
    report: &mut AgentUpdateReport<'_>,
    manifest: &Manifest,
    method: InstallMethod,
    base_url: &str,
) {
    let version = &manifest.version;
    match method {
        InstallMethod::PrebuiltBinary
            if current_release_target().is_some_and(|target| {
                manifest
                    .artifacts
                    .iter()
                    .any(|artifact| artifact.target == target)
            }) =>
        {
            report.recommended_version = Some(version.clone());
            if base_url == DEFAULT_DIST_BASE_URL {
                report.upgrade_command = Some(format!("trace-index update --version {version}"));
            }
        }
        InstallMethod::Cargo if base_url == DEFAULT_DIST_BASE_URL => {
            report.recommended_version = Some(version.clone());
            report.upgrade_command = Some(format!(
                "cargo install trace-index --version {version} --locked"
            ));
        }
        _ => {}
    }
}

fn match_capabilities(
    changes: &[ReleaseChange],
    options: &AgentUpdateOptions<'_>,
    installed: &Capabilities,
    published: &Capabilities,
) -> (Vec<MatchedCapability>, bool) {
    let home = env::var_os("HOME").and_then(|home| Path::new(&home).canonicalize().ok());
    let mut root_evidence = HashMap::new();
    let mut matches: Vec<_> = changes
        .iter()
        .filter(|change| {
            let id = &change.capability_id;
            !installed.has_capability(id)
                && published.has_capability(id)
                && change
                    .runtime
                    .as_deref()
                    .is_none_or(|name| published.has_runtime(name))
        })
        .filter_map(|change| {
            let reason = if options.capability == Some(change.capability_id.as_str()) {
                MatchReason::RequestedCapability
            } else if change.runtime.is_some() && options.runtime == change.runtime.as_deref() {
                MatchReason::RequestedRuntime
            } else {
                match change.audience {
                    Audience::All => MatchReason::GeneralUpdate,
                    Audience::Runtime
                        if change.trace_roots.iter().any(|root| {
                            *root_evidence.entry(root.clone()).or_insert_with(|| {
                                home.as_ref().map_or(TraceEvidence::Incomplete, |home| {
                                    probe_trace_root(home, root)
                                })
                            }) == TraceEvidence::Found
                        }) =>
                    {
                        MatchReason::LocalTrace
                    }
                    Audience::Runtime | Audience::OnRequest => return None,
                }
            };
            Some(MatchedCapability {
                capability_id: change.capability_id.clone(),
                introduced_in: change.introduced_in.clone(),
                summary: change.summary.clone(),
                runtime: change.runtime.clone(),
                reason,
            })
        })
        .collect();
    matches.sort_by_cached_key(|change| {
        let priority = match change.reason {
            MatchReason::RequestedCapability => 0,
            MatchReason::RequestedRuntime => 1,
            MatchReason::GeneralUpdate => 2,
            MatchReason::LocalTrace => 3,
        };
        (priority, parse_semver(&change.introduced_in))
    });
    let incomplete = root_evidence
        .values()
        .any(|evidence| *evidence == TraceEvidence::Incomplete);
    (matches, incomplete)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TraceEvidence {
    Found,
    Absent,
    Incomplete,
}

/// A known Runtime root with a regular trace file is sufficient for a scoped notice.
fn probe_trace_root(home: &Path, root: &str) -> TraceEvidence {
    let root = match home.join(root).canonicalize() {
        Ok(root) => root,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return TraceEvidence::Absent;
        }
        Err(_) => return TraceEvidence::Incomplete,
    };
    if !root.starts_with(home) {
        return TraceEvidence::Absent;
    }
    let mut remaining = MAX_TRACE_ENTRIES;
    visit_trace_directory(&root, 0, &mut remaining)
}

fn visit_trace_directory(path: &Path, depth: usize, remaining: &mut usize) -> TraceEvidence {
    // Dive into projects as they are found rather than spending the budget on the parent listing.
    let Ok(entries) = fs::read_dir(path) else {
        return TraceEvidence::Incomplete;
    };
    let mut incomplete = false;
    for entry in entries {
        if *remaining == 0 {
            return TraceEvidence::Incomplete;
        }
        *remaining -= 1;
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            incomplete = true;
            continue;
        };
        if kind.is_dir() {
            if depth == MAX_TRACE_DEPTH {
                incomplete = true;
                continue;
            }
            match visit_trace_directory(&entry.path(), depth + 1, remaining) {
                TraceEvidence::Found => return TraceEvidence::Found,
                TraceEvidence::Incomplete => incomplete = true,
                TraceEvidence::Absent => {}
            }
        } else if kind.is_file() && is_trace_file(&entry.path()) {
            match entry.metadata() {
                Ok(metadata) if metadata.len() > 0 => return TraceEvidence::Found,
                Ok(_) => {}
                Err(_) => incomplete = true,
            }
        }
    }
    if incomplete {
        TraceEvidence::Incomplete
    } else {
        TraceEvidence::Absent
    }
}
