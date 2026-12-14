use std::io::{self, IsTerminal as _, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser as _;
use clap::error::{ContextKind, ErrorKind};

use super::{
    AssetCommand, Cli, Command, ConfigCommand, DocsCommand, DocsOutput, IndexCommand,
    MAX_SQL_INPUT_BYTES, QueryCommand, QueryFormat, QueryRunArgs, QueryTemplateCommand,
    RecordCommand, RenderArgs, SchemaCommand, StderrProgress, UpdateArgs, WatchCommand,
};
use crate::indexing::indexer::IndexOptions;
use crate::indexing::status::status;
use crate::indexing::sync::{self, SyncRoot};
use crate::indexing::watch::{
    WatchRunConfig, inspect_watch_status, run_watch,
    service::{WatchServiceSpec, install_service, uninstall_service},
};
use crate::ingest::record::{
    export_record, extract_asset, inspect_record, verify_all_records, verify_record,
    verify_records_batch,
};
use crate::interface::config::{self, EffectiveIndexingConfig, LoadedConfig};
use crate::interface::docs;
use crate::interface::output::ResponseEnvelope;
use crate::interface::query::{
    QueryBudget, format_tsv_truncation_notice, parse_cli_query_params, public_schema,
    query_sql_with_params, write_query_tsv,
};
use crate::interface::render::{self, RenderOptions, RenderOutcome};
use crate::interface::template::{TemplateRegistry, execute_template, render_template};
use crate::interface::update::{self, UpdateOptions};
use crate::storage::db::{IndexingPolicy, Store};

pub(crate) fn run() -> Result<()> {
    let Cli {
        config: config_file,
        db: database,
        metadata_db,
        command,
    } = parse_cli();
    match command {
        Command::Docs { command } => run_docs(command),
        Command::Schema { command } => run_declared_schema(command),
        Command::Update(args) => run_update_command(
            args,
            config_file.as_deref(),
            database.as_deref(),
            metadata_db.as_deref(),
        ),
        Command::Config { command } => run_config(
            command,
            config_file.as_deref(),
            database.as_deref(),
            metadata_db.as_deref(),
        ),
        command => {
            let loaded = config::load_selected(
                config_file.as_deref(),
                database.as_deref(),
                metadata_db.as_deref(),
            )?;
            if let Command::Session { command } = command {
                return run_session(command, &loaded);
            }
            if let Command::Query {
                command:
                    QueryCommand::Template {
                        command:
                            command @ (QueryTemplateCommand::List | QueryTemplateCommand::Show { .. }),
                    },
            } = command
            {
                return run_offline_query_template(command, &loaded);
            }
            if let Command::Index {
                command: IndexCommand::Watch { command },
            } = command
            {
                return run_watch_command(command, &loaded, config_file.is_some());
            }
            run_operational(command, &loaded)
        }
    }
}

fn run_operational(command: Command, loaded: &LoadedConfig) -> Result<()> {
    let database = &loaded.effective.database.path;
    let needs_write = matches!(
        &command,
        Command::Index {
            command: IndexCommand::Sync(_)
        }
    );
    let mut store = if needs_write {
        Store::open(database).with_context(|| {
            format!(
                "failed to open index {} for index sync; sync is a write operation. \
                 If the existing indexed facts are sufficient, skip sync and use a read command",
                database.display()
            )
        })
    } else {
        Store::open_read_only_without_metadata(database)
            .with_context(|| format!("failed to open index {}", database.display()))
    }?;

    match command {
        Command::Index { command } => run_index(&mut store, loaded, command),
        Command::Schema { command } => run_schema(&store, command),
        Command::Query { command } => {
            crate::storage::metadata::attach_query(
                store.connection(),
                Some(&loaded.effective.metadata_database.path),
            )?;
            run_query(&store, loaded, command)
        }
        Command::Record { command } => run_record(&store, command),
        Command::Asset { command } => run_asset(&store, command),
        Command::Render(args) => {
            crate::storage::metadata::attach_query(
                store.connection(),
                Some(&loaded.effective.metadata_database.path),
            )?;
            run_render(&store, database, loaded, args)
        }
        Command::Docs { .. }
        | Command::Config { .. }
        | Command::Session { .. }
        | Command::Update(_) => {
            unreachable!("non-operational commands are dispatched before opening the database")
        }
    }
}

fn configured_roots(loaded: &LoadedConfig) -> Vec<SyncRoot> {
    loaded
        .effective
        .roots
        .iter()
        .map(|root| SyncRoot {
            label: root.label.clone(),
            path: root.path.clone(),
            converter: root.converter.clone(),
            include_base: None,
        })
        .collect()
}

fn explicit_roots(
    paths: Vec<PathBuf>,
    loaded: &LoadedConfig,
    command_name: &str,
) -> Result<Vec<SyncRoot>> {
    if paths.is_empty() {
        let roots = configured_roots(loaded);
        if roots.is_empty() {
            bail!("{command_name} requires paths or at least one configured [[roots]] entry");
        }
        return Ok(roots);
    }
    Ok(paths
        .into_iter()
        .enumerate()
        .map(|(index, path)| SyncRoot {
            label: Some(format!("argument-{}", index + 1)),
            path,
            converter: None,
            include_base: None,
        })
        .collect())
}

fn parse_cli() -> Cli {
    match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            let hint = cli_error_hint(&error);
            let _ = error.print();
            if let Some(hint) = hint {
                let _ = writeln!(std::io::stderr(), "\nhint: {hint}");
            }
            std::process::exit(error.exit_code());
        }
    }
}

fn cli_error_hint(error: &clap::Error) -> Option<&'static str> {
    match error.kind() {
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand => {
            let usage = error
                .get(ContextKind::Usage)
                .map(ToString::to_string)
                .unwrap_or_default();
            if usage.contains("trace-index query template run") {
                Some(
                    "pass template parameters with repeatable '-p key=value' (see 'trace-index query template show <NAME>' for exact parameters and 'trace-index query template run --help' for flags).",
                )
            } else if usage.contains("trace-index query run") {
                Some(
                    "pass SQL as a positional argument, '--sql <SQL>', '--stdin' (or piped stdin), or '--file <PATH>' (bind named parameters with '--params-json' or '-p key=value'; default stdout is compact JSON, or pass '--format tsv'; run 'trace-index query run --help' for exact flags).",
                )
            } else if error
                .get(ContextKind::InvalidArg)
                .is_some_and(|arg| arg.to_string().starts_with("--format"))
            {
                Some(
                    "only 'query run' and 'query template run' accept '--format'; other commands write compact JSON to stdout ('docs get' defaults to Markdown and accepts '--output json|markdown'). Run 'trace-index <noun> --help' for exact flags.",
                )
            } else {
                Some(
                    "run 'trace-index --help', 'trace-index <noun> --help', or 'trace-index <noun> <verb> --help' to inspect exact subcommands and flags.",
                )
            }
        }
        _ => None,
    }
}

fn run_update_command(
    args: UpdateArgs,
    config_file: Option<&std::path::Path>,
    database: Option<&std::path::Path>,
    metadata_db: Option<&std::path::Path>,
) -> Result<()> {
    let loaded = config::load_selected(config_file, database, metadata_db).ok();
    if args.cached {
        return print_envelope(&update::agent::check(&update::agent::AgentUpdateOptions {
            base_url: args.base_url.as_deref(),
            allow_http: args.allow_http,
            refresh: args.refresh,
            capability: args.capability.as_deref(),
            runtime: args.runtime.as_deref(),
            config_enabled: loaded.is_some_and(|config| config.effective.update_check.value),
        })?);
    }
    let watch_status = loaded.map(|loaded| inspect_watch_status(&loaded.effective.database.path));
    let report = update::run_update(
        &UpdateOptions {
            check: args.check,
            version: args.version,
            force: args.force,
            base_url: args.base_url,
            allow_http: args.allow_http,
        },
        watch_status.as_ref(),
    )?;
    print_envelope(&report)
}

fn run_docs(command: DocsCommand) -> Result<()> {
    match command {
        DocsCommand::List => print_envelope(&docs::list()),
        DocsCommand::Search { query } => print_envelope(&docs::search(&query)?),
        DocsCommand::Get(args) => {
            if args.list_sections {
                let sections = docs::list_sections(&args.topic)?;
                match args.output {
                    DocsOutput::Markdown => {
                        print_markdown(&docs::format_sections_markdown(&sections))
                    }
                    DocsOutput::Json => print_envelope(&sections),
                }
            } else {
                let document = match args.section.as_deref() {
                    Some(section) => docs::get_section(&args.topic, section)?,
                    None => docs::get(&args.topic)?,
                };
                match args.output {
                    DocsOutput::Markdown => print_markdown(&document.content),
                    DocsOutput::Json => print_envelope(&document),
                }
            }
        }
    }
}

fn run_config(
    command: ConfigCommand,
    config_file: Option<&std::path::Path>,
    database: Option<&std::path::Path>,
    metadata_db: Option<&std::path::Path>,
) -> Result<()> {
    match command {
        ConfigCommand::Init { root, discover } => {
            let mut report = if metadata_db.is_some() {
                config::initialize_selected(config_file, database, metadata_db, &root, discover)?
            } else {
                config::initialize(config_file, database, &root, discover)?
            };
            let mut loaded = config::LoadedConfig {
                effective: report.config,
            };
            config::select_metadata(&mut loaded, metadata_db)?;
            report.config = loaded.effective;
            print_envelope(&report)
        }
        ConfigCommand::Show => {
            let loaded = if metadata_db.is_some() {
                config::load_selected(config_file, database, metadata_db)?
            } else {
                let mut loaded = config::load(config_file, database)?;
                config::select_metadata(&mut loaded, None)?;
                loaded
            };
            print_envelope(&loaded.effective)
        }
        ConfigCommand::Check => {
            let mut report = if metadata_db.is_some() {
                config::check_selected(config_file, database, metadata_db)?
            } else {
                config::check(config_file, database)?
            };
            let mut loaded = config::LoadedConfig {
                effective: report.config,
            };
            config::select_metadata(&mut loaded, metadata_db)?;
            report.config = loaded.effective;
            if let Err(error) =
                crate::storage::metadata::open_read(&report.config.metadata_database.path)
            {
                report.valid = false;
                report.issues.push(config::ConfigCheckIssue {
                    level: config::ConfigCheckLevel::Error,
                    code: "metadata_unreadable",
                    message: error.to_string(),
                    path: Some(report.config.metadata_database.path.clone()),
                });
            }
            let valid = report.valid;
            report.update = update::maybe_check_cached_update(report.config.update_check.value);
            let tty_notice = report.update.clone();
            print_envelope(&report)?;
            if let Some(notice) = tty_notice {
                update::emit_tty_notice_if_interactive(&notice);
            }
            if !valid {
                bail!("configuration check found errors");
            }
            Ok(())
        }
    }
}

fn run_index(store: &mut Store, loaded: &LoadedConfig, command: IndexCommand) -> Result<()> {
    match command {
        IndexCommand::Sync(args) => {
            let stored_policy = store.indexing_policy()?;
            let index_is_empty = store.is_empty()?;
            let policy = resolve_indexing_policy(
                &loaded.effective.indexing,
                stored_policy,
                index_is_empty,
                args.max_record_bytes,
                args.max_text_bytes,
            );
            let roots = explicit_roots(args.paths, loaded, "index sync")?;
            let mut observer = StderrProgress::new(args.progress.into());
            let mut report = sync::execute_observed(
                store,
                &roots,
                &IndexOptions {
                    rebuild: args.rebuild,
                    max_record_bytes: policy.max_indexed_record_bytes,
                    max_text_bytes: policy.max_published_text_bytes,
                },
                &mut observer,
            )?;
            if !args.include_sources {
                report.source_results.retain(|source| {
                    source.malformed_records > 0
                        || source.oversized_records > 0
                        || source.incomplete_tail
                        || source.error.is_some()
                });
            }
            let failed = report.failed_files;
            let discovered = report.discovered_files;
            print_envelope(&report)?;
            // A skipped file is an ordinary finding and stays in the report
            // only. A failed one means a trace this tool reads went unindexed,
            // which the exit status has to say, because a caller that trusts a
            // zero here would go on to query a corpus that is quietly short.
            if failed > 0 {
                bail!(
                    "{failed} of {discovered} discovered files are traces that could not be \
                     indexed; see source_results entries with action=failed"
                );
            }
        }
        IndexCommand::Status => {
            let mut report = status(store, &loaded.effective.database.path)?;
            report.update = update::maybe_check_cached_update(loaded.effective.update_check.value);
            let tty_notice = report.update.clone();
            print_envelope(&report)?;
            if let Some(notice) = tty_notice {
                update::emit_tty_notice_if_interactive(&notice);
            }
        }
        IndexCommand::Watch { .. } => {
            unreachable!("index watch is dispatched before opening the database")
        }
    }
    Ok(())
}

fn run_watch_command(
    command: WatchCommand,
    loaded: &LoadedConfig,
    explicit_config: bool,
) -> Result<()> {
    let database_path = &loaded.effective.database.path;
    match command {
        WatchCommand::Status => print_envelope(&inspect_watch_status(database_path)),
        WatchCommand::Run(args) => {
            if args.max_wait_ms < args.debounce_ms {
                bail!(
                    "--max-wait-ms ({}) must be greater than or equal to --debounce-ms ({})",
                    args.max_wait_ms,
                    args.debounce_ms
                );
            }
            let roots = explicit_roots(args.paths, loaded, "index watch run")?;
            let summary = run_watch(&WatchRunConfig {
                database_path: database_path.clone(),
                roots,
                max_record_bytes: loaded.effective.indexing.max_indexed_record_bytes.value,
                max_text_bytes: loaded.effective.indexing.max_published_text_bytes.value,
                debounce: Duration::from_millis(args.debounce_ms),
                max_wait: Duration::from_millis(args.max_wait_ms),
                reconcile_interval: (args.reconcile_secs > 0)
                    .then(|| Duration::from_secs(args.reconcile_secs)),
                initial_sync: !args.no_initial_sync,
            })?;
            print_envelope(&summary)
        }
        WatchCommand::Install(args) => {
            if args.max_wait_ms < args.debounce_ms {
                bail!(
                    "--max-wait-ms ({}) must be greater than or equal to --debounce-ms ({})",
                    args.max_wait_ms,
                    args.debounce_ms
                );
            }
            if loaded.effective.roots.is_empty() {
                bail!(
                    "index watch install requires at least one configured [[roots]] entry; \
                     run `trace-index config init --discover` or add [[roots]] to your configuration first"
                );
            }
            let binary_path = std::env::current_exe()
                .context("failed to determine current trace-index executable path")?
                .canonicalize()
                .context("failed to canonicalize current trace-index executable path")?;
            let config_path = (explicit_config
                || loaded.effective.config_file.origin.kind != config::OriginKind::Default
                || loaded.effective.config_file.path.is_file())
            .then(|| loaded.effective.config_file.path.clone());
            let report = install_service(
                &WatchServiceSpec {
                    binary_path,
                    config_path,
                    database_path: database_path.clone(),
                    debounce_ms: args.debounce_ms,
                    max_wait_ms: args.max_wait_ms,
                    reconcile_secs: args.reconcile_secs,
                },
                args.dry_run,
            )?;
            print_envelope(&report)
        }
        WatchCommand::Uninstall { dry_run } => {
            let report = uninstall_service(database_path, dry_run)?;
            print_envelope(&report)
        }
    }
}

/// Resolves the policy requested by one synchronization at the point where
/// CLI, configuration, and storage state meet.
fn resolve_indexing_policy(
    configured: &EffectiveIndexingConfig,
    stored: Option<IndexingPolicy>,
    index_is_empty: bool,
    cli_max_record_bytes: Option<usize>,
    cli_max_text_bytes: Option<usize>,
) -> IndexingPolicy {
    let baseline = if index_is_empty {
        IndexingPolicy {
            max_indexed_record_bytes: configured.max_indexed_record_bytes.value,
            max_published_text_bytes: configured.max_published_text_bytes.value,
        }
    } else {
        stored.unwrap_or(IndexingPolicy {
            max_indexed_record_bytes: configured.max_indexed_record_bytes.value,
            max_published_text_bytes: configured.max_published_text_bytes.value,
        })
    };
    IndexingPolicy {
        max_indexed_record_bytes: cli_max_record_bytes.unwrap_or(baseline.max_indexed_record_bytes),
        max_published_text_bytes: cli_max_text_bytes.unwrap_or(baseline.max_published_text_bytes),
    }
}

fn run_schema(store: &Store, command: SchemaCommand) -> Result<()> {
    let (objects, include_descriptions) = match command {
        SchemaCommand::Capabilities => return run_declared_schema(SchemaCommand::Capabilities),
        SchemaCommand::List => (Vec::new(), true),
        SchemaCommand::Get { objects, compact } => (objects, !compact),
    };
    let requested: Vec<&str> = objects.iter().map(String::as_str).collect();
    print_envelope(&public_schema(store, &requested, include_descriptions)?)
}

fn run_offline_query_template(command: QueryTemplateCommand, loaded: &LoadedConfig) -> Result<()> {
    let registry = TemplateRegistry::load(&loaded.effective.config_file.path)?;
    match command {
        QueryTemplateCommand::List => print_envelope(&registry.list_report()),
        QueryTemplateCommand::Show { name } => print_envelope(&registry.show_report(&name)?),
        QueryTemplateCommand::Run(_) => {
            unreachable!("template run opens the index read-only")
        }
    }
}

fn run_query(store: &Store, loaded: &LoadedConfig, command: QueryCommand) -> Result<()> {
    match command {
        QueryCommand::Run(args) => {
            let sql = read_query_sql(&args)?;
            let params = parse_cli_query_params(args.params_json.as_deref(), &args.param)?;
            let report = query_sql_with_params(
                store,
                &sql,
                &params,
                QueryBudget {
                    limit: args.limit,
                    max_cell_bytes: args.max_cell_bytes,
                    max_output_bytes: args.max_output_bytes,
                    timeout: Duration::from_secs(u64::try_from(args.timeout_seconds)?),
                },
            )?;
            emit_query_output(&report, args.format)
        }
        QueryCommand::Template {
            command: QueryTemplateCommand::Run(args),
        } => {
            let registry = TemplateRegistry::load(&loaded.effective.config_file.path)?;
            let entry = registry.get(&args.name)?;
            if args.render {
                let rendered = render_template(entry, store, &args.param)?;
                return print_envelope(&rendered);
            }
            let report = execute_template(
                entry,
                store,
                &args.param,
                args.limit,
                QueryBudget {
                    limit: entry.parsed.header.default_limit,
                    max_cell_bytes: args.max_cell_bytes,
                    max_output_bytes: args.max_output_bytes,
                    timeout: Duration::from_secs(u64::try_from(args.timeout_seconds)?),
                },
            )?;
            match args.format {
                QueryFormat::Json => print_envelope(&report),
                QueryFormat::Tsv => emit_query_output(&report.query, QueryFormat::Tsv),
            }
        }
        QueryCommand::Template {
            command: QueryTemplateCommand::List | QueryTemplateCommand::Show { .. },
        } => unreachable!("offline template commands are dispatched before opening the database"),
    }
}

fn emit_query_output(
    report: &crate::interface::output::SqlQueryReport,
    format: QueryFormat,
) -> Result<()> {
    match format {
        QueryFormat::Json => print_envelope(report),
        QueryFormat::Tsv => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            write_query_tsv(report, &mut lock)?;
            if let Some(notice) = format_tsv_truncation_notice(report) {
                eprintln!("{notice}");
            }
            Ok(())
        }
    }
}

fn read_query_sql(args: &QueryRunArgs) -> Result<String> {
    if let Some(sql) = args.sql.as_ref().or(args.sql_flag.as_ref()) {
        if sql.len() > MAX_SQL_INPUT_BYTES {
            bail!("inline SQL exceeds the {MAX_SQL_INPUT_BYTES}-byte input limit");
        }
        return Ok(sql.clone());
    }

    if let Some(path) = &args.file {
        let file = std::fs::File::open(path)
            .with_context(|| format!("failed to open SQL file {}", path.display()))?;
        return read_bounded_utf8_input(
            file,
            &format!("SQL file {}", path.display()),
            MAX_SQL_INPUT_BYTES,
        );
    }

    if args.stdin {
        return read_bounded_utf8_input(
            std::io::stdin().lock(),
            "SQL from stdin",
            MAX_SQL_INPUT_BYTES,
        );
    }

    if !std::io::stdin().is_terminal() {
        let sql = read_bounded_utf8_input(
            std::io::stdin().lock(),
            "SQL from stdin",
            MAX_SQL_INPUT_BYTES,
        )?;
        if !sql.trim().is_empty() {
            return Ok(sql);
        }
    }

    bail!(
        "missing SQL input: pass a positional <SQL> argument, --sql <SQL>, --file <PATH>, --stdin, or pipe SQL on stdin"
    )
}

fn read_bounded_utf8_input(
    reader: impl std::io::Read,
    source: &str,
    max_bytes: usize,
) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(u64::try_from(max_bytes)? + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {source}"))?;
    if bytes.len() > max_bytes {
        bail!("{source} exceeds the {max_bytes}-byte input limit");
    }
    String::from_utf8(bytes).with_context(|| format!("{source} is not valid UTF-8"))
}

fn run_record(store: &Store, command: RecordCommand) -> Result<()> {
    match command {
        RecordCommand::Inspect(args) => print_envelope(&inspect_record(
            store,
            args.id,
            args.max_record_bytes,
            args.max_value_bytes,
            args.max_output_bytes,
        )?)?,
        RecordCommand::Verify { ids, all } => {
            if all {
                print_envelope(&verify_all_records(store)?)?;
            } else if let [id] = ids.as_slice() {
                print_envelope(&verify_record(store, *id)?)?;
            } else {
                print_envelope(&verify_records_batch(store, &ids)?)?;
            }
        }
        RecordCommand::Export(args) => print_envelope(&export_record(
            store,
            args.id,
            &args.output,
            args.max_bytes,
            args.force,
        )?)?,
    }
    Ok(())
}

fn run_render(
    store: &Store,
    database: &Path,
    loaded: &LoadedConfig,
    args: RenderArgs,
) -> Result<()> {
    if args.open && args.output.as_deref() == Some(Path::new("-")) {
        bail!("--open cannot be combined with `-o -` (stdout output)");
    }
    let options = RenderOptions {
        input: args.input,
        from_session: args.from_session,
        output: args.output,
        force: args.force,
        check: args.check,
        strict: args.strict,
        open: args.open,
        title: args.title,
        timezone: args.timezone,
        no_verify: args.no_verify,
        no_timestamp: args.no_timestamp,
        manifest: args.manifest,
        limit: args.limit,
        max_page_bytes: args.max_page_bytes,
        config_path: loaded.effective.config_file.path.clone(),
    };
    match render::execute(store, database, &options)? {
        RenderOutcome::Check(report) => {
            let valid = report.valid;
            print_envelope(&report)?;
            if !valid {
                bail!("render check found diagnostic errors");
            }
            Ok(())
        }
        RenderOutcome::Rendered {
            report,
            stdout_html,
        } => {
            if let Some(html) = stdout_html {
                let mut stdout = io::stdout().lock();
                stdout.write_all(html.as_bytes())?;
                stdout.flush()?;
                eprintln!(
                    "{}",
                    serde_json::to_string(&ResponseEnvelope { data: &report })?
                );
            } else {
                print_envelope(&report)?;
            }
            Ok(())
        }
        RenderOutcome::Scaffolded { report, stdout_mdx } => {
            if let Some(mdx) = stdout_mdx {
                let mut stdout = io::stdout().lock();
                stdout.write_all(mdx.as_bytes())?;
                stdout.flush()?;
                eprintln!(
                    "{}",
                    serde_json::to_string(&ResponseEnvelope { data: &report })?
                );
            } else {
                print_envelope(&report)?;
            }
            Ok(())
        }
    }
}

fn run_asset(store: &Store, command: AssetCommand) -> Result<()> {
    match command {
        AssetCommand::Extract(args) => print_envelope(&extract_asset(
            store,
            &args.reference,
            &args.output,
            args.max_record_bytes,
            args.max_bytes,
            args.force,
        )?)?,
    }
    Ok(())
}

fn print_envelope(value: &impl serde::Serialize) -> Result<()> {
    print_json(&ResponseEnvelope { data: value })
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    serde_json::to_writer(&mut lock, value).context("failed to serialize JSON output")?;
    writeln!(lock).context("failed to write JSON output")?;
    Ok(())
}

fn print_markdown(markdown: &str) -> Result<()> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    lock.write_all(markdown.as_bytes())
        .context("failed to write Markdown output")?;
    if !markdown.ends_with('\n') {
        writeln!(lock).context("failed to terminate Markdown output")?;
    }
    Ok(())
}

fn run_session(command: super::SessionCommand, loaded: &LoadedConfig) -> Result<()> {
    use super::{MetadataCommand, SessionCommand};
    use crate::storage::metadata;
    let SessionCommand::Metadata { command } = command;
    let path = &loaded.effective.metadata_database.path;
    match command {
        MetadataCommand::Get { target } => {
            print_envelope(&metadata::get(path, &target.runtime, &target.native_id)?)
        }
        MetadataCommand::Delete { target, if_version } => print_envelope(&metadata::write(
            path,
            &target.runtime,
            &target.native_id,
            None,
            if_version,
        )?),
        MetadataCommand::Set {
            target,
            json,
            file,
            stdin: _,
            if_version,
        } => {
            let text = if let Some(text) = json {
                text
            } else if let Some(path) = file {
                std::fs::read_to_string(&path)
                    .with_context(|| format!("failed to read metadata {}", path.display()))?
            } else {
                let mut text = String::new();
                std::io::stdin().read_to_string(&mut text)?;
                text
            };
            print_envelope(&metadata::write(
                path,
                &target.runtime,
                &target.native_id,
                Some(&text),
                if_version,
            )?)
        }
    }
}

fn run_declared_schema(command: SchemaCommand) -> Result<()> {
    match command {
        SchemaCommand::Capabilities => {
            print_envelope(&crate::interface::capabilities::CapabilityReport::installed())
        }
        SchemaCommand::List => {
            print_envelope(&crate::interface::query::describe_schema(&[], true)?)
        }
        SchemaCommand::Get { objects, compact } => {
            let requested: Vec<&str> = objects.iter().map(String::as_str).collect();
            print_envelope(&crate::interface::query::describe_schema(
                &requested, !compact,
            )?)
        }
    }
}
