//! CLI configuration parsing, resolution, initialization, and validation.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::indexing::converter::{
    DEFAULT_CONVERTER_MAX_OUTPUT_BYTES, DEFAULT_CONVERTER_TIMEOUT_SECS, RootConverterConfig,
};
use crate::ingest::source::is_trace_file;
use crate::interface::update::UpdateNotice;

const CONFIG_ENV: &str = "TRACE_INDEX_CONFIG";
const DATABASE_ENV: &str = "TRACE_INDEX_DB";
const METADATA_ENV: &str = "TRACE_INDEX_METADATA_DB";
const CONFIG_SCHEMA_VERSION: u32 = 1;

pub const DEFAULT_MAX_INDEXED_RECORD_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_PUBLISHED_TEXT_BYTES: usize = 64 * 1024;

const TEMPLATE_HEADER: &str = r"# Trace Index configuration.
# Relative paths in this file are resolved against this file's directory.
# Omit `database` to use the platform data directory shown by `config show`.
# `[indexing]` initializes a new database; an indexed database owns its policy.
# Add `[[roots]]` entries with a `path`, or pass paths directly to `index sync`.
# Runtime adapters are detected from Source contents; roots do not select an adapter.
";

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default = "current_schema_version")]
    schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    database: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    metadata_database: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    update_check: Option<bool>,
    #[serde(default)]
    indexing: FileIndexingConfig,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    roots: Vec<FileRootConfig>,
}

impl Default for FileConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            database: None,
            metadata_database: None,
            update_check: None,
            indexing: FileIndexingConfig::default(),
            roots: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileIndexingConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_indexed_record_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_published_text_bytes: Option<usize>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct FileRootConfig {
    #[serde(default, alias = "name", skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    path: PathBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    include: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    converter: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    converter_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    converter_max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    Cli,
    Environment,
    File,
    Default,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConfigOrigin {
    pub kind: OriginKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigFileSelection {
    pub path: PathBuf,
    pub origin: ConfigOrigin,
    pub loaded: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedPath {
    pub path: PathBuf,
    pub origin: ConfigOrigin,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedUsize {
    pub value: usize,
    pub origin: ConfigOrigin,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedBool {
    pub value: bool,
    pub origin: ConfigOrigin,
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectiveIndexingConfig {
    pub max_indexed_record_bytes: ResolvedUsize,
    pub max_published_text_bytes: ResolvedUsize,
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectiveRootConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub converter: Option<RootConverterConfig>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectiveConfig {
    pub schema_version: u32,
    pub config_file: ConfigFileSelection,
    pub database: ResolvedPath,
    pub metadata_database: ResolvedPath,
    pub update_check: ResolvedBool,
    pub indexing: EffectiveIndexingConfig,
    pub roots: Vec<EffectiveRootConfig>,
}

#[derive(Debug)]
pub struct LoadedConfig {
    pub effective: EffectiveConfig,
}

#[derive(Debug, Serialize)]
pub struct ConfigInitReport {
    pub created: bool,
    pub config: EffectiveConfig,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigCheckLevel {
    Warning,
    Error,
}

#[derive(Debug, Serialize)]
pub struct ConfigCheckIssue {
    pub level: ConfigCheckLevel,
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

#[derive(Debug, Serialize)]
pub struct ConfigCheckReport {
    pub valid: bool,
    pub configured_sync_ready: bool,
    pub config: EffectiveConfig,
    pub issues: Vec<ConfigCheckIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<UpdateNotice>,
}

#[derive(Debug)]
struct ResolutionContext {
    cwd: PathBuf,
    home: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    xdg_data_home: Option<PathBuf>,
    config_env: Option<PathBuf>,
    database_env: Option<PathBuf>,
    metadata_env: Option<PathBuf>,
}

#[derive(Debug)]
struct SelectedConfigPath {
    path: PathBuf,
    origin: ConfigOrigin,
    explicit: bool,
}

/// Loads, validates, and resolves the effective configuration.
///
/// # Errors
///
/// Returns an error for missing explicit files, invalid TOML, unsupported
/// values, duplicate roots, invalid environment paths, or unresolved paths.
pub fn load(cli_config: Option<&Path>, cli_database: Option<&Path>) -> Result<LoadedConfig> {
    load_with_context(
        cli_config,
        cli_database,
        &ResolutionContext::from_environment()?,
    )
}

/// Loads index and metadata selections with CLI precedence.
///
/// # Errors
/// Returns an error for invalid configuration or shared database paths.
pub(crate) fn load_selected(
    cli_config: Option<&Path>,
    cli_database: Option<&Path>,
    cli_metadata: Option<&Path>,
) -> Result<LoadedConfig> {
    let mut context = ResolutionContext::from_environment()?;
    if let Some(path) = cli_metadata {
        context.metadata_env = Some(path.to_owned());
    }
    let mut loaded = load_with_context(cli_config, cli_database, &context)?;
    select_metadata(&mut loaded, cli_metadata)?;
    Ok(loaded)
}

fn load_with_context(
    cli_config: Option<&Path>,
    cli_database: Option<&Path>,
    context: &ResolutionContext,
) -> Result<LoadedConfig> {
    let selected = selected_path(cli_config, context)?;
    let config_loaded = selected.path.exists();
    if selected.explicit && !config_loaded {
        bail!(
            "configuration file does not exist: {}",
            selected.path.display()
        );
    }
    let config = if config_loaded {
        let contents = fs::read_to_string(&selected.path)
            .with_context(|| format!("failed to read configuration {}", selected.path.display()))?;
        toml::from_str::<FileConfig>(&contents)
            .with_context(|| format!("failed to parse configuration {}", selected.path.display()))?
    } else {
        FileConfig::default()
    };
    validate_file_config(&config)?;
    resolve_config(config, selected, config_loaded, cli_database, context)
}

fn resolve_config(
    config: FileConfig,
    selected: SelectedConfigPath,
    config_loaded: bool,
    cli_database: Option<&Path>,
    context: &ResolutionContext,
) -> Result<LoadedConfig> {
    let base = selected
        .path
        .parent()
        .expect("absolute configuration paths have a parent");
    let database = if let Some(path) = cli_database {
        ResolvedPath {
            path: resolve_cli_path(path, context)?,
            origin: cli_origin(),
        }
    } else if let Some(path) = &context.database_env {
        validate_explicit_override(path, DATABASE_ENV)?;
        ResolvedPath {
            path: resolve_cli_path(path, context)?,
            origin: environment_origin(DATABASE_ENV),
        }
    } else if let Some(path) = config.database.as_deref() {
        ResolvedPath {
            path: resolve_file_path(path, base, context)?,
            origin: file_origin(),
        }
    } else {
        ResolvedPath {
            path: default_database_path(context)?,
            origin: default_origin(),
        }
    };

    let metadata_database = if let Some(path) = &context.metadata_env {
        validate_explicit_override(path, METADATA_ENV)?;
        ResolvedPath {
            path: resolve_cli_path(path, context)?,
            origin: environment_origin(METADATA_ENV),
        }
    } else if let Some(path) = config.metadata_database.as_deref() {
        ResolvedPath {
            path: resolve_file_path(path, base, context)?,
            origin: file_origin(),
        }
    } else {
        ResolvedPath {
            path: default_database_path(context)?.with_file_name("metadata.sqlite"),
            origin: default_origin(),
        }
    };
    let max_indexed_record_bytes = resolve_usize(
        config.indexing.max_indexed_record_bytes,
        DEFAULT_MAX_INDEXED_RECORD_BYTES,
    );
    let max_published_text_bytes = resolve_usize(
        config.indexing.max_published_text_bytes,
        DEFAULT_MAX_PUBLISHED_TEXT_BYTES,
    );
    let roots = config
        .roots
        .into_iter()
        .map(|root| resolve_root(root, base, context))
        .collect::<Result<Vec<_>>>()?;
    validate_resolved_roots(&roots)?;

    let update_check = match config.update_check {
        Some(value) => ResolvedBool {
            value,
            origin: file_origin(),
        },
        None => ResolvedBool {
            value: true,
            origin: default_origin(),
        },
    };

    Ok(LoadedConfig {
        effective: EffectiveConfig {
            schema_version: config.schema_version,
            config_file: ConfigFileSelection {
                path: selected.path,
                origin: selected.origin,
                loaded: config_loaded,
            },
            database,
            metadata_database,
            update_check,
            indexing: EffectiveIndexingConfig {
                max_indexed_record_bytes,
                max_published_text_bytes,
            },
            roots,
        },
    })
}

/// Creates a validated configuration without overwriting an existing file.
///
/// `cli_roots` are explicit opt-ins. `discover` adds only standard Runtime
/// roots that currently exist. The command does not create a database or index
/// any traces.
///
/// # Errors
///
/// Returns an error when inputs are invalid, the target exists, or the file
/// cannot be created and written.
pub fn initialize(
    cli_config: Option<&Path>,
    cli_database: Option<&Path>,
    cli_roots: &[PathBuf],
    discover: bool,
) -> Result<ConfigInitReport> {
    initialize_selected(cli_config, cli_database, None, cli_roots, discover)
}

/// Initializes only configuration, including an explicit metadata selection.
///
/// # Errors
/// Returns an error for invalid inputs, existing configuration or write failure.
pub(crate) fn initialize_selected(
    cli_config: Option<&Path>,
    cli_database: Option<&Path>,
    cli_metadata: Option<&Path>,
    cli_roots: &[PathBuf],
    discover: bool,
) -> Result<ConfigInitReport> {
    let mut context = ResolutionContext::from_environment()?;
    if let Some(path) = cli_metadata {
        context.metadata_env = Some(path.to_owned());
    }
    let selected = selected_path(cli_config, &context)?;
    if selected.path.exists() {
        bail!(
            "configuration {} already exists; refusing to overwrite it",
            selected.path.display()
        );
    }

    let mut roots = cli_roots
        .iter()
        .map(|path| {
            Ok(FileRootConfig {
                label: None,
                path: resolve_cli_path(path, &context)?,
                include: Vec::new(),
                converter: None,
                converter_timeout_secs: None,
                converter_max_output_bytes: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if discover {
        roots.extend(discover_standard_roots(&context)?);
    }
    deduplicate_file_roots(&mut roots, &context)?;

    let config = FileConfig {
        metadata_database: cli_metadata
            .map(|p| resolve_cli_path(p, &context))
            .transpose()?,
        update_check: None,
        schema_version: CONFIG_SCHEMA_VERSION,
        database: cli_database
            .map(|path| resolve_cli_path(path, &context))
            .transpose()?,
        indexing: FileIndexingConfig {
            max_indexed_record_bytes: Some(DEFAULT_MAX_INDEXED_RECORD_BYTES),
            max_published_text_bytes: Some(DEFAULT_MAX_PUBLISHED_TEXT_BYTES),
        },
        roots,
    };
    validate_file_config(&config)?;
    let body = format!(
        "{TEMPLATE_HEADER}\n{}",
        toml::to_string_pretty(&config).context("failed to render configuration")?
    );
    toml::from_str::<FileConfig>(&body).context("generated configuration did not parse")?;

    // Validate selections before creating the configuration file, including
    // targets whose parent directories have not been created yet.
    let mut checked = resolve_config(
        config,
        SelectedConfigPath {
            path: selected.path.clone(),
            origin: selected.origin.clone(),
            explicit: selected.explicit,
        },
        false,
        cli_database,
        &context,
    )?;
    select_metadata(&mut checked, cli_metadata)?;

    if let Some(parent) = selected.path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create configuration directory {}",
                parent.display()
            )
        })?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&selected.path)
        .with_context(|| {
            format!(
                "failed to create configuration {}; refusing to overwrite an existing file",
                selected.path.display()
            )
        })?;
    file.write_all(body.as_bytes())
        .with_context(|| format!("failed to write configuration {}", selected.path.display()))?;

    let mut loaded = load_with_context(Some(&selected.path), cli_database, &context)?;
    select_metadata(&mut loaded, cli_metadata)?;
    loaded.effective.config_file.origin = selected.origin;
    Ok(ConfigInitReport {
        created: true,
        config: loaded.effective,
    })
}

/// Checks whether the effective configuration is ready for a configured sync.
///
/// This is read-only: it does not create the database or modify roots.
///
/// # Errors
///
/// Returns an error when configuration loading itself fails.
pub fn check(cli_config: Option<&Path>, cli_database: Option<&Path>) -> Result<ConfigCheckReport> {
    check_selected(cli_config, cli_database, None)
}

/// Checks both independently selected databases without creating either.
///
/// # Errors
/// Returns an error when configuration loading fails.
pub(crate) fn check_selected(
    cli_config: Option<&Path>,
    cli_database: Option<&Path>,
    cli_metadata: Option<&Path>,
) -> Result<ConfigCheckReport> {
    let loaded = load_selected(cli_config, cli_database, cli_metadata)?;
    let mut issues = Vec::new();
    if !loaded.effective.config_file.loaded {
        issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Warning,
            code: "configuration_not_found",
            message: "the default configuration file does not exist; built-in defaults are active"
                .to_owned(),
            path: None,
        });
    }
    if loaded.effective.roots.is_empty() {
        issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Warning,
            code: "no_configured_roots",
            message: "index sync needs explicit PATHS because no roots are configured".to_owned(),
            path: None,
        });
    }

    let mut canonical_roots = HashMap::new();
    for root in &loaded.effective.roots {
        check_configured_root(root, &mut canonical_roots, &mut issues);
    }
    check_database_path(&loaded.effective.database.path, &mut issues);
    for issue in
        crate::interface::template::validate_user_templates(&loaded.effective.config_file.path)
    {
        issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Error,
            code: "invalid_query_template",
            message: issue.message,
            path: Some(issue.path),
        });
    }
    let valid = !issues
        .iter()
        .any(|issue| matches!(issue.level, ConfigCheckLevel::Error));
    let configured_sync_ready = valid && !loaded.effective.roots.is_empty();
    Ok(ConfigCheckReport {
        valid,
        configured_sync_ready,
        config: loaded.effective,
        issues,
        update: None,
    })
}

fn resolve_root(
    root: FileRootConfig,
    base: &Path,
    context: &ResolutionContext,
) -> Result<EffectiveRootConfig> {
    let converter = root
        .converter
        .map(|command| -> Result<RootConverterConfig> {
            let command = resolve_converter_command(command, base, context)?;
            Ok(RootConverterConfig {
                command,
                include: root.include,
                timeout_secs: root
                    .converter_timeout_secs
                    .unwrap_or(DEFAULT_CONVERTER_TIMEOUT_SECS),
                max_output_bytes: root
                    .converter_max_output_bytes
                    .unwrap_or(DEFAULT_CONVERTER_MAX_OUTPUT_BYTES),
            })
        })
        .transpose()?;
    Ok(EffectiveRootConfig {
        label: root.label,
        path: resolve_file_path(&root.path, base, context)?,
        converter,
    })
}

fn check_configured_root(
    root: &EffectiveRootConfig,
    canonical_roots: &mut HashMap<PathBuf, PathBuf>,
    issues: &mut Vec<ConfigCheckIssue>,
) {
    if let Some(converter) = &root.converter
        && let Some(executable) = converter.command.first()
        && is_explicit_executable_path(executable)
    {
        let exe_path = Path::new(executable);
        if !is_executable_file(exe_path) {
            issues.push(ConfigCheckIssue {
                level: ConfigCheckLevel::Error,
                code: "converter_unavailable",
                message: format!(
                    "configured converter executable does not exist or is not executable: {executable}"
                ),
                path: Some(exe_path.to_path_buf()),
            });
        }
    }
    match fs::metadata(&root.path) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(metadata)
            if metadata.is_file()
                && match &root.converter {
                    Some(conv) => conv.matches_path(
                        root.path.parent().unwrap_or(&root.path),
                        &root.path,
                    ),
                    None => is_trace_file(&root.path),
                } => {}
        Ok(_) => issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Error,
            code: "unsupported_root_type",
            message: if root.converter.is_some() {
                "a converter root must be a directory or a regular file matching its include patterns"
                    .to_owned()
            } else {
                "a root must be a directory, a .jsonl file, a Codex .jsonl.zst file, or a DSH .jsonl.zstd file"
                    .to_owned()
            },
            path: Some(root.path.clone()),
        }),
        Err(error) => {
            issues.push(ConfigCheckIssue {
                level: ConfigCheckLevel::Error,
                code: "root_unavailable",
                message: format!("failed to inspect configured root: {error}"),
                path: Some(root.path.clone()),
            });
            return;
        }
    }
    match root.path.canonicalize() {
        Ok(canonical) => {
            if let Some(previous) = canonical_roots.insert(canonical, root.path.clone()) {
                issues.push(ConfigCheckIssue {
                    level: ConfigCheckLevel::Error,
                    code: "duplicate_canonical_root",
                    message: format!(
                        "this root resolves to the same location as {}",
                        previous.display()
                    ),
                    path: Some(root.path.clone()),
                });
            }
        }
        Err(error) => issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Error,
            code: "root_canonicalization_failed",
            message: format!("failed to canonicalize configured root: {error}"),
            path: Some(root.path.clone()),
        }),
    }
}

fn check_database_path(path: &Path, issues: &mut Vec<ConfigCheckIssue>) {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            check_existing_database_format(path, issues);
            return;
        }
        Ok(_) => {
            issues.push(ConfigCheckIssue {
                level: ConfigCheckLevel::Error,
                code: "unsupported_database_type",
                message: "the database path exists but is not a file".to_owned(),
                path: Some(path.to_path_buf()),
            });
            return;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            issues.push(ConfigCheckIssue {
                level: ConfigCheckLevel::Error,
                code: "database_path_unavailable",
                message: format!("failed to inspect database path: {error}"),
                path: Some(path.to_path_buf()),
            });
            return;
        }
    }

    let Some(existing_ancestor) = path.ancestors().skip(1).find(|ancestor| ancestor.exists())
    else {
        issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Error,
            code: "database_parent_unavailable",
            message: "no existing ancestor is available for the database directory".to_owned(),
            path: path.parent().map(Path::to_path_buf),
        });
        return;
    };
    if !existing_ancestor.is_dir() {
        issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Error,
            code: "database_parent_not_directory",
            message: "an existing database path ancestor is not a directory".to_owned(),
            path: Some(existing_ancestor.to_path_buf()),
        });
    }
}

fn check_existing_database_format(path: &Path, issues: &mut Vec<ConfigCheckIssue>) {
    let Ok(connection) = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let Ok(version): Result<u32, _> =
        connection.pragma_query_value(None, "user_version", |row| row.get(0))
    else {
        return;
    };
    let current = crate::storage::schema::STORAGE_FORMAT;
    if version != 0 && version != current {
        let message = if version == 5 && current == 6 {
            format!(
                "existing database uses Storage Format {version} (current build writes Format {current}); read commands remain compatible, and the next `index sync` or `index watch` will migrate it in place without re-scanning sources"
            )
        } else {
            format!(
                "existing database uses Storage Format {version} (current build writes Format {current}); read commands remain compatible, while `index sync` and `index watch` require rebuilding into a new Format {current} database"
            )
        };
        issues.push(ConfigCheckIssue {
            level: ConfigCheckLevel::Warning,
            code: "database_format_upgrade_required",
            message,
            path: Some(path.to_path_buf()),
        });
    }
}

fn validate_file_config(config: &FileConfig) -> Result<()> {
    if config.schema_version != CONFIG_SCHEMA_VERSION {
        bail!(
            "configuration schema_version {} is not supported; this binary supports schema_version {CONFIG_SCHEMA_VERSION}",
            config.schema_version
        );
    }
    if config.indexing.max_indexed_record_bytes == Some(0) {
        bail!("indexing.max_indexed_record_bytes must be greater than zero");
    }
    if config.indexing.max_published_text_bytes == Some(0) {
        bail!("indexing.max_published_text_bytes must be greater than zero");
    }
    if config
        .database
        .as_deref()
        .is_some_and(|path| path.as_os_str().is_empty())
    {
        bail!("database must not be empty when supplied");
    }
    for (index, root) in config.roots.iter().enumerate() {
        if root.path.as_os_str().is_empty() {
            bail!("roots[{index}].path must not be empty");
        }
        if root
            .label
            .as_deref()
            .is_some_and(|label| label.trim().is_empty())
        {
            bail!("roots[{index}].label must not be empty when supplied");
        }
        if let Some(command) = &root.converter {
            if command.is_empty() || command[0].trim().is_empty() {
                bail!("roots[{index}].converter must be a non-empty command array");
            }
            if root.include.is_empty() {
                bail!(
                    "roots[{index}].converter requires at least one roots[{index}].include pattern"
                );
            }
            if root.include.iter().any(|pattern| pattern.trim().is_empty()) {
                bail!("roots[{index}].include patterns must not be empty");
            }
            if root.converter_timeout_secs == Some(0) {
                bail!("roots[{index}].converter_timeout_secs must be greater than zero");
            }
            if root.converter_max_output_bytes == Some(0) {
                bail!("roots[{index}].converter_max_output_bytes must be greater than zero");
            }
        } else {
            if !root.include.is_empty() {
                bail!("roots[{index}].include requires roots[{index}].converter");
            }
            if root.converter_timeout_secs.is_some() {
                bail!("roots[{index}].converter_timeout_secs requires roots[{index}].converter");
            }
            if root.converter_max_output_bytes.is_some() {
                bail!(
                    "roots[{index}].converter_max_output_bytes requires roots[{index}].converter"
                );
            }
        }
    }
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_explicit_executable_path(executable: &str) -> bool {
    executable.starts_with('~') || executable.contains('/') || executable.contains('\\')
}

fn resolve_converter_command(
    mut command: Vec<String>,
    base: &Path,
    context: &ResolutionContext,
) -> Result<Vec<String>> {
    if let Some(executable) = command.first_mut()
        && is_explicit_executable_path(executable)
    {
        let resolved = resolve_file_path(Path::new(executable.as_str()), base, context)?;
        *executable = resolved.to_string_lossy().into_owned();
    }
    Ok(command)
}

fn validate_resolved_roots(roots: &[EffectiveRootConfig]) -> Result<()> {
    let mut paths = HashSet::new();
    for (index, root) in roots.iter().enumerate() {
        if !paths.insert(root.path.clone()) {
            bail!(
                "roots[{index}].path duplicates another configured root: {}",
                root.path.display()
            );
        }
    }
    Ok(())
}

fn deduplicate_file_roots(
    roots: &mut Vec<FileRootConfig>,
    context: &ResolutionContext,
) -> Result<()> {
    let mut paths = HashSet::new();
    let mut deduplicated = Vec::with_capacity(roots.len());
    for root in roots.drain(..) {
        let path = resolve_cli_path(&root.path, context)?;
        let identity = path.canonicalize().unwrap_or_else(|_| path.clone());
        if paths.insert(identity) {
            deduplicated.push(FileRootConfig { path, ..root });
        }
    }
    *roots = deduplicated;
    Ok(())
}

fn discover_standard_roots(context: &ResolutionContext) -> Result<Vec<FileRootConfig>> {
    let home = required_home(context).context(
        "--discover requires HOME, a platform home directory, or explicit --root paths instead",
    )?;
    Ok([
        ("codex", home.join(".codex/sessions")),
        ("pi", home.join(".pi/agent/sessions")),
        ("pi-swarms", home.join(".pi/agent/swarms")),
        ("dsh", home.join(".dsh/sessions")),
        ("claude", home.join(".claude/projects")),
        ("antigravity", home.join(".gemini/antigravity-cli/brain")),
        ("traex", home.join(".trae/cli/sessions")),
        ("workbuddy", home.join(".workbuddy/projects")),
        ("workbuddy-ai", home.join(".workbuddy-ai/projects")),
        ("codebuddy", home.join(".codebuddy/projects")),
        ("kimi", home.join(".kimi/sessions")),
    ]
    .into_iter()
    .filter(|(_, path)| path.is_dir())
    .map(|(label, path)| FileRootConfig {
        label: Some(label.to_owned()),
        path,
        include: Vec::new(),
        converter: None,
        converter_timeout_secs: None,
        converter_max_output_bytes: None,
    })
    .collect())
}

fn selected_path(
    cli_path: Option<&Path>,
    context: &ResolutionContext,
) -> Result<SelectedConfigPath> {
    if let Some(path) = cli_path {
        return Ok(SelectedConfigPath {
            path: resolve_cli_path(path, context)?,
            origin: cli_origin(),
            explicit: true,
        });
    }
    if let Some(path) = &context.config_env {
        validate_explicit_override(path, CONFIG_ENV)?;
        return Ok(SelectedConfigPath {
            path: resolve_cli_path(path, context)?,
            origin: environment_origin(CONFIG_ENV),
            explicit: true,
        });
    }
    Ok(SelectedConfigPath {
        path: default_config_path(context)?,
        origin: default_origin(),
        explicit: false,
    })
}

fn default_config_path(context: &ResolutionContext) -> Result<PathBuf> {
    let base = if let Some(base) = &context.xdg_config_home {
        base.clone()
    } else {
        required_home(context)?.join(".config")
    };
    absolute_standard_directory(base, "XDG_CONFIG_HOME")
        .map(|path| path.join("trace-index/config.toml"))
}

fn default_database_path(context: &ResolutionContext) -> Result<PathBuf> {
    let base = if let Some(base) = &context.xdg_data_home {
        base.clone()
    } else {
        required_home(context)?.join(".local/share")
    };
    absolute_standard_directory(base, "XDG_DATA_HOME")
        .map(|path| path.join("trace-index/index.sqlite"))
}

fn absolute_standard_directory(path: PathBuf, name: &str) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path)
    } else {
        bail!(
            "{name} must be an absolute path, got {}; unset it or use an absolute path",
            path.display()
        )
    }
}

fn resolve_cli_path(path: &Path, context: &ResolutionContext) -> Result<PathBuf> {
    make_absolute(expand_tilde(path, context.home.as_deref())?, &context.cwd)
}

fn resolve_file_path(path: &Path, base: &Path, context: &ResolutionContext) -> Result<PathBuf> {
    make_absolute(expand_tilde(path, context.home.as_deref())?, base)
}

fn make_absolute(path: PathBuf, base: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path
    } else {
        base.join(path)
    };
    if absolute.is_absolute() {
        Ok(absolute)
    } else {
        bail!(
            "failed to resolve an absolute path from {}",
            absolute.display()
        )
    }
}

fn expand_tilde(path: &Path, home: Option<&Path>) -> Result<PathBuf> {
    let text = path.to_string_lossy();
    if text == "~" {
        return Ok(required_expansion_home(home)?.to_path_buf());
    }
    if let Some(remainder) = text.strip_prefix("~/") {
        return Ok(required_expansion_home(home)?.join(remainder));
    }
    if text.starts_with('~') {
        bail!("only '~' and '~/' home expansion are supported: {text:?}");
    }
    Ok(path.to_path_buf())
}

fn required_expansion_home(home: Option<&Path>) -> Result<&Path> {
    let home =
        home.context("home directory is unavailable; use an absolute path instead of '~'")?;
    validate_home(home)?;
    Ok(home)
}

fn required_home(context: &ResolutionContext) -> Result<&Path> {
    let home = context
        .home
        .as_deref()
        .context("home directory is unavailable; set the relevant XDG directory or use an explicit absolute path")?;
    validate_home(home)?;
    Ok(home)
}

fn validate_home(home: &Path) -> Result<()> {
    if home.is_absolute() {
        Ok(())
    } else {
        bail!("HOME must be an absolute path, got {}", home.display())
    }
}

fn validate_explicit_override(path: &Path, name: &str) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("{name} is set but empty");
    }
    Ok(())
}

fn resolve_usize(value: Option<usize>, default: usize) -> ResolvedUsize {
    match value {
        Some(value) => ResolvedUsize {
            value,
            origin: file_origin(),
        },
        None => ResolvedUsize {
            value: default,
            origin: default_origin(),
        },
    }
}

fn current_schema_version() -> u32 {
    CONFIG_SCHEMA_VERSION
}

fn cli_origin() -> ConfigOrigin {
    ConfigOrigin {
        kind: OriginKind::Cli,
        detail: None,
    }
}

fn environment_origin(name: &str) -> ConfigOrigin {
    ConfigOrigin {
        kind: OriginKind::Environment,
        detail: Some(name.to_owned()),
    }
}

fn file_origin() -> ConfigOrigin {
    ConfigOrigin {
        kind: OriginKind::File,
        detail: None,
    }
}

fn default_origin() -> ConfigOrigin {
    ConfigOrigin {
        kind: OriginKind::Default,
        detail: None,
    }
}

impl ResolutionContext {
    fn from_environment() -> Result<Self> {
        let cwd = env::current_dir().context("failed to read current working directory")?;
        let home = home_directory();
        Ok(Self {
            cwd,
            home,
            xdg_config_home: optional_standard_directory("XDG_CONFIG_HOME"),
            xdg_data_home: optional_standard_directory("XDG_DATA_HOME"),
            config_env: environment_override(CONFIG_ENV),
            database_env: environment_override(DATABASE_ENV),
            metadata_env: environment_override(METADATA_ENV),
        })
    }
}

fn optional_standard_directory(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn environment_override(name: &str) -> Option<PathBuf> {
    env::var_os(name).map(PathBuf::from)
}

fn home_directory() -> Option<PathBuf> {
    if let Some(home) = non_empty_environment("HOME") {
        return Some(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let Some(profile) = non_empty_environment("USERPROFILE") {
        return Some(PathBuf::from(profile));
    }
    #[cfg(windows)]
    if let (Some(drive), Some(path)) = (
        non_empty_environment("HOMEDRIVE"),
        non_empty_environment("HOMEPATH"),
    ) {
        return Some(PathBuf::from(drive).join(path));
    }
    None
}

fn non_empty_environment(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|value| !value.is_empty())
}

/// Resolves a CLI metadata override without changing the index selection.
///
/// # Errors
/// Returns an error for an invalid path or a shared index/metadata file.
pub(crate) fn select_metadata(loaded: &mut LoadedConfig, path: Option<&Path>) -> Result<()> {
    if let Some(path) = path {
        loaded.effective.metadata_database = ResolvedPath {
            path: resolve_cli_path(path, &ResolutionContext::from_environment()?)?,
            origin: cli_origin(),
        };
    }
    validate_distinct_databases(
        &loaded.effective.database.path,
        &loaded.effective.metadata_database.path,
    )
}

fn validate_distinct_databases(index: &Path, metadata: &Path) -> Result<()> {
    fn normalized(path: &Path) -> Result<PathBuf> {
        if path.exists() {
            return Ok(path.canonicalize()?);
        }
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            return Ok(normalized(parent)?.join(name));
        }
        if path.components().next_back() == Some(std::path::Component::ParentDir) {
            let mut parent = normalized(path.parent().context("invalid parent path")?)?;
            parent.pop();
            return Ok(parent);
        }
        Ok(path.to_owned())
    }
    anyhow::ensure!(
        normalized(index)? != normalized(metadata)?,
        "index and metadata database paths must differ"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let (Ok(a), Ok(b)) = (fs::metadata(index), fs::metadata(metadata)) {
            anyhow::ensure!(
                (a.dev(), a.ino()) != (b.dev(), b.ino()),
                "index and metadata database paths refer to the same file"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::tempdir;

    use super::{CONFIG_SCHEMA_VERSION, OriginKind, ResolutionContext, load_with_context};

    fn context(directory: &Path) -> ResolutionContext {
        ResolutionContext {
            cwd: directory.to_path_buf(),
            home: Some(directory.join("home")),
            xdg_config_home: Some(directory.join("config")),
            xdg_data_home: Some(directory.join("data")),
            config_env: None,
            database_env: None,
            metadata_env: None,
        }
    }

    #[test]
    fn resolves_every_effective_path_to_an_absolute_path() {
        let directory = tempdir().expect("temporary directory");
        let config = directory.path().join("config.toml");
        fs::write(
            &config,
            r#"database = "data/index.sqlite"
[[roots]]
label = "traces"
path = "sessions"
"#,
        )
        .expect("write configuration");

        let loaded = load_with_context(
            Some(Path::new("config.toml")),
            None,
            &context(directory.path()),
        )
        .expect("load configuration");
        assert_eq!(
            loaded.effective.database.path,
            directory.path().join("data/index.sqlite")
        );
        assert_eq!(
            loaded.effective.roots[0].path,
            directory.path().join("sessions")
        );
        assert_eq!(loaded.effective.config_file.path, config);
    }

    #[test]
    fn applies_database_precedence_and_reports_its_origin() {
        let directory = tempdir().expect("temporary directory");
        let config = directory.path().join("config.toml");
        fs::write(&config, "database = 'file.sqlite'\n").expect("write configuration");
        let mut context = context(directory.path());
        context.database_env = Some(PathBuf::from("environment.sqlite"));

        let from_environment =
            load_with_context(Some(&config), None, &context).expect("load environment override");
        assert_eq!(
            from_environment.effective.database.path,
            directory.path().join("environment.sqlite")
        );
        assert_eq!(
            from_environment.effective.database.origin.kind,
            OriginKind::Environment
        );

        let from_cli = load_with_context(Some(&config), Some(Path::new("cli.sqlite")), &context)
            .expect("load CLI override");
        assert_eq!(
            from_cli.effective.database.path,
            directory.path().join("cli.sqlite")
        );
        assert_eq!(from_cli.effective.database.origin.kind, OriginKind::Cli);
    }

    #[test]
    fn uses_xdg_data_home_for_the_default_database() {
        let directory = tempdir().expect("temporary directory");
        let loaded = load_with_context(None, None, &context(directory.path()))
            .expect("load built-in configuration");
        assert_eq!(
            loaded.effective.database.path,
            directory.path().join("data/trace-index/index.sqlite")
        );
        assert_eq!(loaded.effective.database.origin.kind, OriginKind::Default);
    }

    #[test]
    fn rejects_an_unknown_configuration_version() {
        let directory = tempdir().expect("temporary directory");
        let config = directory.path().join("config.toml");
        fs::write(
            &config,
            format!("schema_version = {}\n", CONFIG_SCHEMA_VERSION + 1),
        )
        .expect("write configuration");
        let error = load_with_context(Some(&config), None, &context(directory.path()))
            .expect_err("unknown schema must fail");
        assert!(error.to_string().contains("schema_version"));
    }

    #[test]
    fn rejects_an_empty_database_path_in_the_file() {
        let directory = tempdir().expect("temporary directory");
        let config = directory.path().join("config.toml");
        fs::write(&config, "database = ''\n").expect("write configuration");
        let error = load_with_context(Some(&config), None, &context(directory.path()))
            .expect_err("empty database path must fail during loading");
        assert!(error.to_string().contains("database must not be empty"));
    }

    #[test]
    fn reads_the_legacy_root_name_as_a_diagnostic_label() {
        let directory = tempdir().expect("temporary directory");
        let config = directory.path().join("config.toml");
        fs::write(
            &config,
            "[[roots]]\nname = 'legacy-codex'\npath = 'sessions'\n",
        )
        .expect("write legacy configuration");

        let loaded = load_with_context(Some(&config), None, &context(directory.path()))
            .expect("load legacy root name");
        assert_eq!(
            loaded.effective.roots[0].label.as_deref(),
            Some("legacy-codex")
        );
    }

    #[test]
    fn explicit_missing_configuration_is_an_error() {
        let directory = tempdir().expect("temporary directory");
        let missing = directory.path().join("missing.toml");
        let error = load_with_context(Some(&missing), None, &context(directory.path()))
            .expect_err("missing config must fail");
        assert!(error.to_string().contains("does not exist"));
    }

    #[test]
    fn absolute_overrides_do_not_require_a_home_directory() {
        let directory = tempdir().expect("temporary directory");
        let config = directory.path().join("config.toml");
        let database = directory.path().join("index.sqlite");
        fs::write(&config, "schema_version = 1\n").expect("write configuration");
        let context = ResolutionContext {
            cwd: directory.path().to_path_buf(),
            home: None,
            xdg_config_home: None,
            xdg_data_home: Some(directory.path().join("data")),
            config_env: None,
            database_env: None,
            metadata_env: None,
        };

        let loaded = load_with_context(Some(&config), Some(&database), &context)
            .expect("absolute overrides do not need HOME");
        assert_eq!(loaded.effective.database.path, database);
    }

    #[test]
    fn selected_cli_values_do_not_validate_lower_priority_environment_values() {
        let directory = tempdir().expect("temporary directory");
        let config = directory.path().join("config.toml");
        let database = directory.path().join("index.sqlite");
        fs::write(&config, "schema_version = 1\n").expect("write configuration");
        let context = ResolutionContext {
            cwd: directory.path().to_path_buf(),
            home: Some(PathBuf::from("relative-home")),
            xdg_config_home: Some(PathBuf::from("relative-config")),
            xdg_data_home: Some(PathBuf::from("relative-data")),
            config_env: Some(PathBuf::new()),
            database_env: Some(PathBuf::new()),
            metadata_env: Some(directory.path().join("metadata.sqlite")),
        };

        let loaded = load_with_context(Some(&config), Some(&database), &context)
            .expect("CLI values must suppress invalid lower-priority values");
        assert_eq!(loaded.effective.config_file.origin.kind, OriginKind::Cli);
        assert_eq!(loaded.effective.database.origin.kind, OriginKind::Cli);
    }

    #[test]
    fn discover_standard_roots_includes_pi_swarms_when_present() {
        let directory = tempdir().expect("temporary directory");
        let ctx = context(directory.path());
        let home = ctx.home.as_ref().expect("test home");
        let sessions = home.join(".pi/agent/sessions");
        let swarms = home.join(".pi/agent/swarms");
        fs::create_dir_all(&sessions).expect("create sessions");
        fs::create_dir_all(&swarms).expect("create swarms");

        let roots = super::discover_standard_roots(&ctx).expect("discover standard roots");
        let labels_and_paths: Vec<(&str, &Path)> = roots
            .iter()
            .map(|r| (r.label.as_deref().unwrap_or(""), r.path.as_path()))
            .collect();
        assert!(labels_and_paths.contains(&("pi", sessions.as_path())));
        assert!(labels_and_paths.contains(&("pi-swarms", swarms.as_path())));
    }
}
