//! On-demand release capability matching using the existing update cache.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::fs;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::tempdir;

use super::{
    CACHE_TTL_MS, CURRENT_VERSION, CachedUpdateCheck, DEFAULT_DIST_BASE_URL, InstallMethod,
    curl_download, current_release_target, detect_install_method_paths, is_newer_version,
    now_epoch_ms, parse_semver, read_cache, resolve_base_url, resolve_cache_path,
    update_check_disabled, validate_base_url, write_cache,
};
use crate::interface::capabilities::{Capabilities, valid_id};

pub(crate) const CAPABILITY_ID: &str = "agent-update-notices";

const MANIFEST_MAX_BYTES: u64 = 512 * 1024;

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
pub(super) struct Manifest {
    schema_version: u32,
    version: String,
    artifacts: Vec<Artifact>,
    capabilities: Option<Capabilities>,
    #[serde(default)]
    capability_versions: BTreeMap<String, String>,
    #[serde(default)]
    changes: Vec<ReleaseChange>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum MatchReason {
    GeneralUpdate,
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
    result.changes = match_capabilities(&manifest.changes, options, &installed, published);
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
        } else {
            "no_matching_changes"
        }
    } else {
        "matching_changes"
    };
    Ok(result)
}

fn cached_manifest(base_url: &str, allow_http: bool, refresh: bool) -> Option<Manifest> {
    let path = resolve_cache_path();
    let previous = path
        .as_ref()
        .and_then(|path| read_cache(path))
        .filter(|entry| entry.matches_source(base_url));
    if !refresh
        && let Some(cached) = previous.as_ref()
        && cached.capabilities_checked
        && now_epoch_ms().saturating_sub(cached.checked_at_ms) < CACHE_TTL_MS
    {
        return previous?.manifest.filter(valid_manifest);
    }
    let manifest = fetch_manifest(base_url, allow_http).filter(valid_manifest);
    let latest_version = manifest
        .as_ref()
        .map(|manifest| manifest.version.clone())
        .or_else(|| previous.and_then(|cached| cached.latest_version));
    let cached = CachedUpdateCheck {
        checked_at_ms: now_epoch_ms(),
        base_url: base_url.to_owned(),
        latest_version,
        capabilities_checked: true,
        manifest,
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
) -> Vec<MatchedCapability> {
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
            } else if options.capability.is_none()
                && options.runtime.is_none()
                && matches!(change.audience, Audience::All)
            {
                MatchReason::GeneralUpdate
            } else {
                return None;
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
        };
        (priority, parse_semver(&change.introduced_in))
    });
    matches
}
