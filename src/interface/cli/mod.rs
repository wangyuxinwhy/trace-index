use std::ops::RangeInclusive;
use std::path::PathBuf;

use anyhow::Result;
use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum, builder::RangedU64ValueParser};

use crate::indexing::telemetry::{ProgressMode, StderrProgress};

mod run;

pub(crate) use run::run;

const DEFAULT_MAX_TEXT_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_RECORD_READ_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_MAX_VALUE_BYTES: usize = 16 * 1024;
const DEFAULT_MAX_ASSET_BYTES: usize = 32 * 1024 * 1024;
const MAX_SQL_INPUT_BYTES: usize = 1024 * 1024;
const LIMIT_RANGE: RangeInclusive<u64> = 1..=10_000;
const MAX_CELL_BYTES_RANGE: RangeInclusive<u64> = 1..=1_048_576;
const MAX_OUTPUT_BYTES_RANGE: RangeInclusive<u64> = 1_024..=16_777_216;
const TIMEOUT_SECONDS_RANGE: RangeInclusive<u64> = 1..=300;
pub(crate) const ROOT_AFTER_HELP: &str = r"Start here (for Agents):
  trace-index query template run recent-sessions --format tsv
  trace-index query template run search-sessions -p query='<TERMS>' --format tsv
  trace-index query template run session-transcript -p session=<ID> --format tsv
  trace-index docs get start-here
  trace-index schema list


  Built-in templates (* = required; run `query template show <NAME>` for full params/SQL):
    recent-sessions      List recently active sessions (runtime, cwd, since, until)
    search-sessions      FTS candidate hits aggregated by session (query*, runtime, exclude_session, cwd, roles, since, until, min_hits)
    search-items         FTS candidate items with match-centered previews (query*, session, exclude_session, runtime, roles, since, until, contains, sort, include_provenance, max_chars)
    search-tool-calls    Search/list tool calls paired with tool.output; query searches arguments/commands, not tool_name (query, tool_name, runtime, session, exclude_session, since, until, failed_only, include_provenance, max_chars)
    search-tool-outputs  Search/inspect tool.output items paired with calling tool metadata (query, session, runtime, tool_name, failed_only, since, until, include_provenance, max_chars)
    session-loops        Outline one session's loops with UTC start timestamp, counts, outcome, and request/answer previews (session*, since, until, tail_loops, from_loop, to_loop, max_chars)
    session-transcript   Read one session timeline (session*, since, until, tail_loops, from_loop, to_loop, after_item_id, roles, include_reasoning, include_tools, include_runtime, include_provenance, max_chars)
    item-context         Neighborhood around one item_id across its session (item_id*, window, include_reasoning, include_provenance, max_chars)
    read-items           Read bounded or paged verbatim text for verified item_ids (item_ids*, offset, max_chars, include_provenance)
    shell-calls          Audit shell calls + paired tool.output (program, session, runtime, since, until, failed_only, max_chars)
    tool-usage           Aggregate tool calls across runtimes and call roles (runtime, session, since, until, include_failures)

  User templates for recurring read-only SQL live under <templates_dir>/<name>.sql
  (see `query template list` and `docs get how-to/query-evidence`; derive from
  `query template show` / `--render` with user consent and validate with `config check`).

  Help, bundled docs, and Schema discovery match this binary. Discover exact
  names and shapes before writing custom SQL; do not guess relations, columns, or flags.

Conceptual model:
  Source ──contains──> Record
  one or more Sources ──support──> Session ──contains──> Loop ──contains──> Item
  Item ──cites──> one or more physical Records

  Source   One physical Runtime trace input.
  Record   One complete Runtime record with a byte range and fingerprint.
  Session  One continuing logical Agent context, supported by one or more Sources.
  Loop     One outer Agent execution lifecycle inside a Session.
  Item     One independently queryable fact from Agent execution and the default query root.

  Loops order by session_position; Items inside a Loop order by loop_position
  (Session-level Items may have NULL loop_id; use LEFT JOIN loops when preserving
  all session items). Every Item cites a non-empty record_ids array.

Semantic model and SQL encoding:
  Each Item has Semantic = {role, value, evidence_strength} (`structural` or `heuristic`).
  The role selects the typed value; items.semantic is the stable SQL encoding—read fields
  with json_extract(items.semantic, '$.role') (not `->`). Top-level domain TextContent is
  encoded as {blob_id} and resolved through blobs only when a query needs text.
  loops.model and loops.usage are JSON; cached/cache_write are subsets of input, reasoning
  is a subset of output, and total tokens = input + output (never double-count subsets).

Semantic role vocabulary:
  human.request               Human input that opens a new Loop.
  human.steering              Human input delivered while the current Loop is still running.
  agent.commentary            Agent progress or intermediate communication emitted during a Loop.
  agent.final_answer          The Agent response marked as final for a Loop.
  agent.reasoning             Reasoning exposed by the Runtime as full text, a summary, or unavailable.
  agent.tool_call             A Runtime tool invocation with Agent-authored arguments.
  agent.tool_call.shell       A tool invocation whose command-bearing arguments also have parsed shell structure.
  agent.delegation            Work the Agent sends to a child Agent, optionally linked to its Session.
  tool.output                 The result returned by a tool, optionally linked to the calling Item.
  subagent.activity           Intermediate activity associated with a child Session.
  subagent.report             A result returned from a child Session to its parent Agent.
  runtime.instructions        Instructions injected by the Runtime or harness, not Human input.
  runtime.context             Environment, memory, file, or Session context supplied by the Runtime, not Human input.
  runtime.state               Runtime-owned state or a state change placed on the Session timeline.
  runtime.notice              A Runtime-owned informational or control event placed on the Session timeline.
  runtime.compaction_summary  A Runtime-produced summary that replaces earlier context.
  runtime.unknown             Meaningful bounded Runtime content whose more specific stable role is not yet known.

Public SQL surface (do not query internal storage tables):
  Domain Relations: sources, records, sessions, loops, items
  Access Relations: blobs, item_search, tool_call_search (text lookup and candidate retrieval; not domain objects)
  Caller-owned data: session_metadata (independent JSON store; see `session --help` and `docs get how-to/session-metadata`)

  Public columns (exact names; use `schema get <RELATION>... --compact` for types/nullability):
    sources           source_id, locator, runtime
    records           record_id, source_id, source_position, content_range, fingerprint, occurred_at
    sessions          session_id, runtime, native_id, identity_record_id, created_at, name, working_directory, source_ids, forked_from, delegated_from
    loops             loop_id, session_id, session_position, native_id, start_record_id, end, model, usage
    items             item_id, session_id, loop_id, loop_position, occurred_at, record_ids, semantic
    blobs             blob_id, text, full_bytes, estimated_tokens
    item_search       text
    tool_call_search  input_text
    session_metadata  session_id, runtime, native_id, metadata, version, updated_at

Session identity:
  sessions.session_id is the Trace Index-local join key; sessions.native_id is the
  Runtime-native identity. Report native_id together with runtime; keep session_id for joins.

Query correctly:
  1. Start from items and select facts with semantic.role.
  2. Join sessions or loops when Runtime, context, time, or order defines scope.
  3. Read non-text semantic.value members directly; join blobs only for text.
  4. Follow record_ids only for exact Runtime evidence or index-integrity debugging.
  5. Use `schema get` for column types/nullability and `docs get <topic> --list-sections / --section <heading>` for targeted docs (e.g. `docs get reference/public-schema --section 'Semantic SQL encoding'`).
  6. Text search: `item_search(search_query('...'))` (Format 5+, `rowid = items.item_id`) covers conversation text (excludes tool calls, tool.output, and runtime bookkeeping); `tool_call_search(search_query('...'))` (Format 6+, `rowid = items.item_id`) covers bounded `agent.tool_call`/`agent.tool_call.shell` inputs (excludes `tool_name` and `tool.output`)—use `search-tool-calls`, `search-tool-outputs`, or `shell-calls` for tool calls/outputs.
  7. `query run` accepts positional SQL, `--sql <SQL>`, `--file`, or piped stdin (`--stdin` optional when piped). Check stderr for `notice:` (or JSON `complete: false` and `hint`) before treating results as exhaustive.

Investigation defaults (details in `docs get how-to/query-evidence`):
  - Orient with the conversation spine: start with human.request, human.steering, agent.commentary, and agent.final_answer. This is an orientation view, not the complete evidence set.
  - Narrow candidates before expanding text: count/scope first; use `session-loops` to map long sessions before reading transcripts, and `read-items` (`-p item_ids=...`, optional `-p offset=...`) for verbatim/paged reading instead of dumping large transcript ranges; a text-search hit is only a candidate—confirm Session, time, role, and exact Blob text before citing.
  - Match evidence depth to the claim: Human roles support Human requests/decisions; Agent commentary/answers show proposals/reports; Tool Calls/Outputs show execution; Records prove raw Runtime fields.
  - Order Loops by session_position and Items by loop_position rather than relying on timestamps or numeric ids alone.
  - Preserve population denominators: report contributing and missing counts separately; an inner join can silently redefine the population, and missing is not zero.
  - Verify completeness at each boundary: query completeness, cell/Blob truncation, and Runtime Tool Output truncation. These are independent boundaries.
  - Stop when the requested claim is supported; preserve unresolved ambiguity instead of guessing.

Operational boundary:
  Reads never synchronize or mutate the index. Query directly by default; check
  `index status` for coverage, freshness, and live `index watch` state, and run
  `index sync` only when newly written traces are required. Commands default to
  compact JSON on stdout (`--format tsv` for compact tabular query rows); progress
  and diagnostics use stderr.

Use '<noun> --help' for capabilities and '<noun> <verb> --help' for exact
arguments, defaults, limits, side effects, and command-specific examples.";

const INDEX_SYNC_AFTER_HELP: &str = r"Mutation and input behavior:
  This command writes the index on demand (opt-in index watch run also writes
  incrementally). With PATHS, it synchronizes those files or directories.
  Without PATHS, it uses the configured [[roots]].
  The first sync stores the effective Record and text byte limits as one
  database-wide policy. An indexed database owns and reuses that policy; an
  explicit conflicting limit is rejected. Changing policy requires a new
  database and a complete reindex.
  The final JSON envelope is written to stdout; progress is written to stderr.

Examples:
  trace-index index sync
  trace-index index sync ~/.codex/sessions ~/.claude/projects --progress ndjson";

const INDEX_STATUS_AFTER_HELP: &str = r"Behavior:
  Opens the selected existing database read-only. It does not discover or
  synchronize traces. The result includes Source coverage, freshness,
  stale_projection_sources (omitted when zero; counts indexed Sources whose
  stored projection revision predates the current Adapter and will be
  re-projected automatically by `index sync`), live index watch status for
  this database, observed semantic roles, and the stored indexing policy when
  one has been established.

Example:
  trace-index index status";

const INDEX_WATCH_RUN_AFTER_HELP: &str = r"Behavior:
  Watches configured [[roots]] (or explicit PATHS) using OS filesystem events
  and incrementally synchronizes only changed trace files after a per-file
  debounce window, backed by a low-frequency periodic reconcile (--reconcile-secs,
  0 to disable) in case OS notifications lag or overflow. Holds an exclusive
  advisory lock so at most one watcher runs per database, drops SQLite handles
  between batches, and writes NDJSON events to stderr while returning a final
  JSON summary on stdout at shutdown.

Example:
  trace-index index watch run";

const INDEX_WATCH_STATUS_AFTER_HELP: &str = r"Behavior:
  Read-only check of whether an index watch process currently holds the advisory
  lock for the selected database and whether a user-level OS service definition
  is installed. Does not open or create the database.

Example:
  trace-index index watch status";

const INDEX_WATCH_INSTALL_AFTER_HELP: &str = r"Behavior:
  Explicitly opts in to a user-level OS background service (macOS LaunchAgent or
  Linux systemd --user) running `trace-index index watch run` for the selected
  database. Requires at least one configured [[roots]] entry. Installing
  trace-index itself never registers background processes. Use --dry-run to
  inspect the generated service path and definition without writing or loading
  anything.

Example:
  trace-index index watch install";

const INDEX_WATCH_UNINSTALL_AFTER_HELP: &str = r"Behavior:
  Unloads and removes the user-level OS background service installed for the
  selected database. Use --dry-run to inspect the target service without changes.

Example:
  trace-index index watch uninstall";

const UPDATE_AFTER_HELP: &str = r"Behavior:
  In upgrade mode, checks GitHub Releases (or TRACE_INDEX_DIST_BASE_URL /
  --base-url), downloads the platform archive, verifies its SHA-256 digest,
  archive contents, and --version output, then atomically replaces the
  current executable. --check only inspects the release and can write a cache.
  Detects Cargo/Homebrew installs and reports package-manager upgrade
  instructions unless --force is passed. Updates the 24h local cache used
  by passive update hints on `index status` and `config check` (disable passive
  checks with TRACE_INDEX_NO_UPDATE_CHECK=1 or `update_check = false`).

  Inspect installed capabilities offline with `schema capabilities`.
  When a task encounters a missing capability or asks about upgrades, use
  --check --cached with --capability <ID> or --runtime <NAME>. This reuses
  the 24h update cache and passive-check opt-outs. --refresh fetches again.
  The explicit check may contact the release source and write the cache;
  normal trace queries never run it automatically.
  data.requested_support reports installed and latest_release support and
  first_verified_release when known. A null latest_release means unknown.
  data.recommended_version requires an installable release that supports
  every task requirement and adds at least one missing capability. Without
  task requirements, data.changes lists broadly useful missing capabilities.
  The default distribution may include an upgrade command. Upgrade only
  when requested.

Examples:
  trace-index update --check
  trace-index update --check --cached
  trace-index update
  trace-index update --version 0.9.0";

const DOCS_AFTER_HELP: &str = r"Behavior:
  Reads documentation bundled with this binary without loading configuration or
  opening the database. The global --config and --db selectors are accepted for
  command-tree consistency but have no effect on docs commands.";

const DOCS_GET_AFTER_HELP: &str = r#"Behavior:
  Reads one bundled documentation topic without loading configuration or opening
  the database. The global --config and --db selectors are accepted for
  command-tree consistency but have no effect on docs commands.
  For long topics, use --list-sections to inspect headings and --section <HEADING>
  to read only the matching section(s) without truncating output.

Examples:
  trace-index docs get reference/public-schema --list-sections
  trace-index docs get reference/public-schema --section "Semantic SQL encoding""#;

const SCHEMA_GET_AFTER_HELP: &str = r"Behavior:
  Returns one or more public relations in the requested order (deduplicating
  repeated names) without opening or creating the database.

Example:
  trace-index schema get sessions loops items blobs --compact";

const QUERY_TEMPLATE_AFTER_HELP: &str = r"Behavior:
  Discovers built-in SQL templates and optional user templates under
  <templates_dir>/*.sql (path reported by `query template list`; format in
  `docs get how-to/query-evidence`). Validate user templates with `config check`.";

const QUERY_TEMPLATE_RUN_AFTER_HELP: &str = r"Behavior:
  Renders and executes one named read-only SQL template against the existing
  index using native SQLite :param binding (zero text interpolation).
  Pass --render to open the index read-only, resolve typed params (such as
  session_ref and time), and print the expanded SQL and bound JSON parameters
  as JSON without executing; pass that SQL and params into
  `query run --params-json ...` to customize freely.
  Templates declare a default_limit that sets the row limit unless --limit is passed.
  --format tsv writes only the tab-separated header and rows on stdout (omitting
  JSON envelope fields such as template/origin/resolved), with incompleteness and
  cell-truncation notices on stderr (empty when complete and untruncated; exit 0).

Examples:
  trace-index query template run search-items -p query='needle phrase' -p since=7d --format tsv
  trace-index query template run session-transcript -p session=1 -p tail_loops=5 --render";

const QUERY_RUN_AFTER_HELP: &str = r#"Behavior:
  Runs one read-only statement against the existing index. It never refreshes
  traces. Inspect relation names and JSON shapes with schema list/get first.
  Bind named SQL parameters (:name) with --params-json '<JSON>' (preserves JSON
  types: integer, real, null, string) and/or repeatable -p/--param key=value
  (binds as TEXT and overrides matching keys). Default output is a compact JSON
  envelope on stdout. Pass --format tsv for a tab-separated header and rows on
  stdout (\, tab, LF, CR are backslash-escaped; NULL and empty string both render
  empty; incompleteness and cell-truncation notices are written to stderr, which
  stays empty when complete and untruncated, with exit status 0; see
  docs get reference/output-contract).

Examples:
  trace-index query run \
    "SELECT json_extract(semantic, '$.role') AS role, COUNT(*) AS item_count FROM items GROUP BY role"

  Use --stdin for multiline SQL (or pipe stdin directly) so the shell does not
  turn newlines into a literal \n sequence:

  trace-index query run --format tsv --params-json '{"loop_id":1}' --stdin <<'SQL'
  SELECT loop_position, json_extract(semantic, '$.role') AS role
  FROM items
  WHERE loop_id = :loop_id
  ORDER BY loop_position;
  SQL

Conditional workflows:
  trace-index docs get how-to/query-evidence
  trace-index docs get how-to/search-literals"#;

const RECORD_EXPORT_AFTER_HELP: &str = r"Behavior:
  Verifies the Record against its Source before writing exact bytes. The
  destination must not exist unless --force is supplied.

Example:
  trace-index record export 12345 --output record.jsonl";

const RECORD_INSPECT_AFTER_HELP: &str = r"Behavior:
  Verifies the indexed byte range against its Source, then returns a bounded,
  display-safe representation. Inline media is represented by an Asset reference.

Example:
  trace-index record inspect 12345";

const RECORD_VERIFY_AFTER_HELP: &str = r"Behavior:
  Checks the original Source bytes without returning the Record body. Integrity
  findings such as verified, source_missing, source_short, or hash_mismatch are
  returned as data. Passing multiple IDs or --all returns a batch summary
  (total, verified, failed, results) sharing one handle-caching verifier.

Examples:
  trace-index record verify 12345
  trace-index record verify 12345 12346
  trace-index record verify --all";

const ASSET_EXTRACT_AFTER_HELP: &str = r"Behavior:
  Verifies the supporting Record, decodes the referenced inline payload, and
  refuses to replace an existing destination unless --force is supplied.

Example:
  trace-index asset extract '12345#/payload/content/1/image_url' --output image.png";

const CONFIG_INIT_AFTER_HELP: &str = r"Behavior:
  Creates and validates one configuration file without replacing an existing
  file. It does not create the database or synchronize traces. --root is an
  explicit opt-in; --discover adds only standard Runtime roots that exist.
  --db records the initial database path, and [indexing] initializes only a new
  or empty database.

Examples:
  trace-index config init --discover
  trace-index config init --root ~/.codex/sessions --root /work/traces
  trace-index --db /work/trace-index.sqlite config init --root /work/traces";

const CONFIG_SHOW_AFTER_HELP: &str = r"Behavior:
  Returns absolute configured paths and the origin of each selected or defaulted
  value. Indexing values initialize a new or empty database; use index status
  for an established policy. This command does not inspect roots or open the database.

Example:
  trace-index config show";

const CONFIG_CHECK_AFTER_HELP: &str = r"Behavior:
  Resolves the same configuration file, database path, and roots as operational
  commands, then checks root existence, type, canonical duplication, database
  path ancestry, existing database Storage Format compatibility, metadata store
  readability, and user SQL templates. It is read-only and does not require the
  database to exist.
  Any issue with level=error produces valid=false and exit 1 after the JSON
  report. A warning-only report exits 0 even when configured_sync_ready=false,
  because index sync can still receive explicit PATHS.

Example:
  trace-index config check";

#[derive(Debug, Parser)]
#[command(
    name = "trace-index",
    version,
    about,
    after_help = ROOT_AFTER_HELP,
    disable_help_subcommand = true
)]
pub(crate) struct Cli {
    /// Configuration file path.
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// `SQLite` index path.
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    /// Independent caller-owned metadata database; --db does not change it.
    #[arg(long, global = true)]
    metadata_db: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
#[allow(
    clippy::large_enum_variant,
    reason = "the command is parsed once, so boxing its flat CLI arguments adds indirection without value"
)]
enum Command {
    /// Store and read caller-defined Session data, independent of trace indexing
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Read documentation bundled with the current CLI.
    #[command(after_help = DOCS_AFTER_HELP)]
    Docs {
        #[command(subcommand)]
        command: DocsCommand,
    },

    /// Initialize and inspect trace-index configuration.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Maintain and inspect the current trace index.
    Index {
        #[command(subcommand)]
        command: IndexCommand,
    },

    /// Describe the public SQL query contract and compiled capabilities.
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },

    /// Execute one bounded read-only SQL statement against public relations.
    Query {
        #[command(subcommand)]
        command: QueryCommand,
    },

    /// Inspect, verify, or export physical JSONL records.
    Record {
        #[command(subcommand)]
        command: RecordCommand,
    },

    /// Extract inline media referenced by Records.
    Asset {
        #[command(subcommand)]
        command: AssetCommand,
    },

    /// Check for updates or self-update the trace-index binary from published releases.
    #[command(after_help = UPDATE_AFTER_HELP)]
    Update(UpdateArgs),
}

#[derive(Debug, Args)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "Clap validates independent CLI switches"
)]
pub(crate) struct UpdateArgs {
    /// Only check for a newer release without downloading or replacing the binary.
    #[arg(long)]
    pub(crate) check: bool,

    /// Match published capabilities using a bounded, cached release check.
    #[arg(long, requires = "check", conflicts_with_all = ["version", "force"])]
    pub(crate) cached: bool,

    /// Fetch release metadata even if the update cache is fresh.
    #[arg(long, requires = "cached")]
    pub(crate) refresh: bool,

    /// Include an update that adds the capability required for the current task.
    #[arg(long, requires = "cached", value_name = "ID")]
    pub(crate) capability: Option<String>,

    /// Include an update that adds this Runtime required for the current task.
    #[arg(long, requires = "cached", value_name = "NAME")]
    pub(crate) runtime: Option<String>,

    /// Install a specific release version instead of the latest published release.
    #[arg(long, value_name = "VERSION")]
    pub(crate) version: Option<String>,

    /// Replace the executable even if already on the target version or installed via Cargo/Homebrew.
    #[arg(long)]
    pub(crate) force: bool,

    /// Override the GitHub Releases base URL (defaults to published releases or `TRACE_INDEX_DIST_BASE_URL`).
    #[arg(long, value_name = "URL")]
    pub(crate) base_url: Option<String>,

    /// Permit plain HTTP for --base-url (intended only for local testing).
    #[arg(long)]
    pub(crate) allow_http: bool,
}

#[derive(Debug, Subcommand)]
enum DocsCommand {
    /// List bundled documentation topics.
    #[command(after_help = DOCS_AFTER_HELP)]
    List,

    /// Get one documentation topic.
    #[command(after_help = DOCS_GET_AFTER_HELP)]
    Get(DocsGetArgs),

    /// Search bundled documentation topics.
    #[command(after_help = DOCS_AFTER_HELP)]
    Search {
        /// Case-insensitive text to find.
        query: String,
    },
}

#[derive(Debug, Args)]
struct DocsGetArgs {
    /// Documentation topic name.
    topic: String,

    /// Output Markdown directly or return a compact JSON document.
    #[arg(long, value_enum, default_value_t = DocsOutput::Markdown)]
    output: DocsOutput,

    /// Return only matching Markdown heading section(s) (case-insensitive substring match).
    #[arg(long, value_name = "HEADING", conflicts_with = "list_sections")]
    section: Option<String>,

    /// List the Markdown section headings in this topic instead of the full body.
    #[arg(long, conflicts_with = "section")]
    list_sections: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum DocsOutput {
    Markdown,
    Json,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliProgress {
    Auto,
    Human,
    Ndjson,
    Off,
}

impl From<CliProgress> for ProgressMode {
    fn from(value: CliProgress) -> Self {
        match value {
            CliProgress::Auto => Self::Auto,
            CliProgress::Human => Self::Human,
            CliProgress::Ndjson => Self::Ndjson,
            CliProgress::Off => Self::Off,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Create a new configuration file without overwriting an existing one.
    #[command(after_help = CONFIG_INIT_AFTER_HELP)]
    Init {
        /// Add one trace file or directory to the new configuration; repeatable.
        #[arg(long, value_name = "PATH")]
        root: Vec<PathBuf>,

        #[arg(
            long,
            help = "Add standard Codex, Pi, Claude Code, Antigravity CLI, DeepSeek Harness (DSH), TraeX, WorkBuddy/CodeBuddy, and legacy Kimi CLI roots that currently exist"
        )]
        discover: bool,
    },

    /// Show resolved configuration values and their origins.
    #[command(after_help = CONFIG_SHOW_AFTER_HELP)]
    Show,

    /// Validate configuration and configured root readiness without mutation.
    #[command(after_help = CONFIG_CHECK_AFTER_HELP)]
    Check,
}

#[derive(Debug, Subcommand)]
enum IndexCommand {
    /// Incrementally index supported Agent trace files or directories.
    Sync(IndexSyncArgs),

    /// Show index coverage, parse status, source freshness, and live watch status.
    #[command(after_help = INDEX_STATUS_AFTER_HELP)]
    Status,

    /// Keep the index fresh via opt-in event-driven watching and user OS services.
    Watch {
        #[command(subcommand)]
        command: WatchCommand,
    },
}

#[derive(Debug, Subcommand)]
enum WatchCommand {
    /// Run a foreground event-driven watcher for configured roots or explicit paths.
    #[command(after_help = INDEX_WATCH_RUN_AFTER_HELP)]
    Run(WatchRunArgs),

    /// Inspect live watcher and user OS service status without mutating anything.
    #[command(after_help = INDEX_WATCH_STATUS_AFTER_HELP)]
    Status,

    /// Install and start an opt-in user OS service (launchd / systemd --user) for this database.
    #[command(after_help = INDEX_WATCH_INSTALL_AFTER_HELP)]
    Install(WatchInstallArgs),

    /// Stop and remove the user OS service installed for this database.
    #[command(after_help = INDEX_WATCH_UNINSTALL_AFTER_HELP)]
    Uninstall {
        /// Preview the target service path without unloading or deleting files.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Args)]
struct WatchRunArgs {
    /// Trace JSONL files, compressed Codex .jsonl.zst or DSH .jsonl.zstd files, or directories to watch instead of configured roots.
    paths: Vec<PathBuf>,

    /// Quiet window in milliseconds after the last file write before syncing.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = crate::indexing::watch::DEFAULT_DEBOUNCE_MS,
        value_parser = parse_debounce_ms
    )]
    debounce_ms: u64,

    /// Maximum wait in milliseconds before flushing a continuously streaming file.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = crate::indexing::watch::DEFAULT_MAX_WAIT_MS,
        value_parser = parse_max_wait_ms
    )]
    max_wait_ms: u64,

    /// Periodic incremental reconcile interval in seconds to recover missed OS events (0 disables).
    #[arg(
        long,
        value_name = "SECS",
        default_value_t = crate::indexing::watch::DEFAULT_RECONCILE_SECS,
        value_parser = parse_reconcile_secs
    )]
    reconcile_secs: u64,

    /// Skip the catch-up synchronization on startup and wait only for new events.
    #[arg(long)]
    no_initial_sync: bool,
}

#[derive(Debug, Args)]
struct WatchInstallArgs {
    /// Quiet window in milliseconds after the last file write before syncing.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = crate::indexing::watch::DEFAULT_DEBOUNCE_MS,
        value_parser = parse_debounce_ms
    )]
    debounce_ms: u64,

    /// Maximum wait in milliseconds before flushing a continuously streaming file.
    #[arg(
        long,
        value_name = "MS",
        default_value_t = crate::indexing::watch::DEFAULT_MAX_WAIT_MS,
        value_parser = parse_max_wait_ms
    )]
    max_wait_ms: u64,

    /// Periodic incremental reconcile interval in seconds to recover missed OS events (0 disables).
    #[arg(
        long,
        value_name = "SECS",
        default_value_t = crate::indexing::watch::DEFAULT_RECONCILE_SECS,
        value_parser = parse_reconcile_secs
    )]
    reconcile_secs: u64,

    /// Preview the generated service path and definition without writing or loading it.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Args)]
#[command(after_help = INDEX_SYNC_AFTER_HELP)]
struct IndexSyncArgs {
    /// Trace JSONL files, compressed Codex .jsonl.zst or DSH .jsonl.zstd files, or directories to index recursively.
    paths: Vec<PathBuf>,

    /// Rebuild matching sources even when their indexed prefix is unchanged.
    #[arg(long)]
    rebuild: bool,

    /// Request maximum bytes indexed for one JSONL Record in this sync.
    ///
    /// The built-in value is 16777216.
    #[arg(long, value_name = "BYTES", value_parser = parse_positive_usize)]
    max_record_bytes: Option<usize>,

    /// Request maximum bytes published for one Semantic text value in this sync.
    ///
    /// The built-in value is 65536.
    #[arg(long, value_name = "BYTES", value_parser = parse_positive_usize)]
    max_text_bytes: Option<usize>,

    /// Include one result object per discovered source in the final envelope.
    #[arg(long)]
    include_sources: bool,

    /// Progress rendering for this synchronization.
    #[arg(long, value_enum, default_value_t = CliProgress::Auto)]
    progress: CliProgress,
}

#[derive(Debug, Subcommand)]
enum SchemaCommand {
    /// List public SQL relations and their descriptions.
    List,

    /// List compiled query templates, Runtimes, and features without opening an index.
    Capabilities,

    /// Get one or more public SQL relations' schemas.
    #[command(after_help = SCHEMA_GET_AFTER_HELP)]
    Get {
        /// One or more public relation names.
        #[arg(required = true, num_args = 1.., value_name = "OBJECT")]
        objects: Vec<String>,

        /// Omit descriptions and return only names, types, and nullability.
        #[arg(long)]
        compact: bool,
    },
}

#[derive(Debug, Subcommand)]
enum QueryCommand {
    /// Run one bounded read-only SQL statement.
    Run(QueryRunArgs),

    /// Discover, inspect, render, or run named read-only SQL templates.
    #[command(after_help = QUERY_TEMPLATE_AFTER_HELP)]
    Template {
        #[command(subcommand)]
        command: QueryTemplateCommand,
    },
}

#[derive(Debug, Subcommand)]
enum QueryTemplateCommand {
    /// List built-in and configured user SQL templates without opening the database.
    List,

    /// Show one SQL template's parameters and source SQL without opening the database.
    Show {
        /// Template name.
        name: String,
    },

    /// Render or execute one named SQL template with typed parameter binding.
    Run(QueryTemplateRunArgs),
}

#[derive(Debug, Args)]
#[command(after_help = QUERY_TEMPLATE_RUN_AFTER_HELP)]
struct QueryTemplateRunArgs {
    /// Template name (see `query template list`).
    name: String,

    /// Bind one template parameter as key=value (repeatable).
    #[arg(short = 'p', long = "param", value_name = "KEY=VALUE")]
    param: Vec<String>,

    /// Print the rendered SQL and bound JSON parameters without executing the query.
    #[arg(long)]
    render: bool,

    /// Output format for executed query results.
    #[arg(long, value_enum, default_value_t = QueryFormat::Json)]
    format: QueryFormat,

    #[arg(
        long,
        help = range_help("Override the template's default row limit", &LIMIT_RANGE),
        value_parser = bounded_usize_parser(LIMIT_RANGE)
    )]
    limit: Option<usize>,

    #[arg(
        long,
        default_value_t = DEFAULT_MAX_TEXT_BYTES,
        help = range_help("Maximum UTF-8 bytes returned for one text or blob cell", &MAX_CELL_BYTES_RANGE),
        value_parser = bounded_usize_parser(MAX_CELL_BYTES_RANGE)
    )]
    max_cell_bytes: usize,

    #[arg(
        long,
        default_value_t = DEFAULT_MAX_OUTPUT_BYTES,
        help = range_help("Maximum serialized bytes returned across query rows", &MAX_OUTPUT_BYTES_RANGE),
        value_parser = bounded_usize_parser(MAX_OUTPUT_BYTES_RANGE)
    )]
    max_output_bytes: usize,

    #[arg(
        long,
        default_value_t = 30,
        help = range_help("Abort the query after this many seconds", &TIMEOUT_SECONDS_RANGE),
        value_parser = bounded_usize_parser(TIMEOUT_SECONDS_RANGE)
    )]
    timeout_seconds: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum QueryFormat {
    Json,
    Tsv,
}

#[derive(Debug, Args)]
#[command(after_help = QUERY_RUN_AFTER_HELP)]
#[command(group(
    ArgGroup::new("input")
        .required(false)
        .multiple(false)
        .args(["sql", "sql_flag", "file", "stdin"])
))]
struct QueryRunArgs {
    /// SQL statement to execute. Prefer --file or --stdin (or piped stdin) for multiline SQL.
    sql: Option<String>,

    /// SQL statement to execute (flag alias for positional SQL).
    #[arg(long = "sql", value_name = "SQL")]
    sql_flag: Option<String>,

    /// Read the SQL statement from a UTF-8 file.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,

    /// Read the SQL statement from standard input (also automatic when stdin is piped).
    #[arg(long)]
    stdin: bool,

    /// Bind one named SQL parameter as key=value (text; repeatable).
    #[arg(short = 'p', long = "param", value_name = "KEY=VALUE")]
    param: Vec<String>,

    /// Bind typed named SQL parameters from a JSON object (e.g. from `query template run --render`).
    #[arg(long, value_name = "JSON")]
    params_json: Option<String>,

    /// Output format for query results.
    #[arg(long, value_enum, default_value_t = QueryFormat::Json)]
    format: QueryFormat,

    #[arg(
        long,
        default_value_t = 1_000,
        help = range_help("Maximum rows returned", &LIMIT_RANGE),
        value_parser = bounded_usize_parser(LIMIT_RANGE)
    )]
    limit: usize,

    #[arg(
        long,
        default_value_t = DEFAULT_MAX_TEXT_BYTES,
        help = range_help("Maximum UTF-8 bytes returned for one text or blob cell", &MAX_CELL_BYTES_RANGE),
        value_parser = bounded_usize_parser(MAX_CELL_BYTES_RANGE)
    )]
    max_cell_bytes: usize,

    #[arg(
        long,
        default_value_t = DEFAULT_MAX_OUTPUT_BYTES,
        help = range_help("Maximum serialized bytes returned across query rows", &MAX_OUTPUT_BYTES_RANGE),
        value_parser = bounded_usize_parser(MAX_OUTPUT_BYTES_RANGE)
    )]
    max_output_bytes: usize,

    #[arg(
        long,
        default_value_t = 30,
        help = range_help("Abort the query after this many seconds", &TIMEOUT_SECONDS_RANGE),
        value_parser = bounded_usize_parser(TIMEOUT_SECONDS_RANGE)
    )]
    timeout_seconds: usize,
}

#[derive(Debug, Subcommand)]
enum RecordCommand {
    /// Verify and inspect one display-safe source-backed Record representation.
    #[command(after_help = RECORD_INSPECT_AFTER_HELP)]
    Inspect(RecordInspectArgs),

    /// Verify one or more Records against their original source bytes.
    #[command(after_help = RECORD_VERIFY_AFTER_HELP)]
    Verify {
        /// Numeric Record identities, as returned by `records.record_id`.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        ids: Vec<i64>,

        /// Verify every indexed Record in the database.
        #[arg(long)]
        all: bool,
    },

    /// Write one byte-exact verified Record to a file.
    Export(RecordExportArgs),
}

#[derive(Debug, Args)]
struct RecordInspectArgs {
    /// Numeric Record identity, as returned by `records.record_id`.
    id: i64,

    /// Maximum source Record bytes to materialize for representation.
    #[arg(long, default_value_t = DEFAULT_MAX_RECORD_READ_BYTES)]
    max_record_bytes: u64,

    #[arg(
        long,
        default_value_t = DEFAULT_MAX_VALUE_BYTES,
        help = range_help("Maximum bytes retained for one scalar string value", &MAX_CELL_BYTES_RANGE),
        value_parser = bounded_usize_parser(MAX_CELL_BYTES_RANGE)
    )]
    max_value_bytes: usize,

    #[arg(
        long,
        default_value_t = DEFAULT_MAX_OUTPUT_BYTES,
        help = range_help("Maximum bytes retained for the structural representation", &MAX_OUTPUT_BYTES_RANGE),
        value_parser = bounded_usize_parser(MAX_OUTPUT_BYTES_RANGE)
    )]
    max_output_bytes: usize,
}

#[derive(Debug, Args)]
#[command(after_help = RECORD_EXPORT_AFTER_HELP)]
struct RecordExportArgs {
    /// Numeric Record identity, as returned by `records.record_id`.
    id: i64,

    /// Destination for the byte-exact JSONL Record.
    #[arg(long)]
    output: PathBuf,

    /// Maximum Record bytes written by this command.
    #[arg(long, default_value_t = DEFAULT_MAX_RECORD_READ_BYTES)]
    max_bytes: u64,

    /// Replace an existing destination.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Subcommand)]
enum AssetCommand {
    /// Decode one inline asset and write it to a file.
    #[command(after_help = ASSET_EXTRACT_AFTER_HELP)]
    Extract(AssetExtractArgs),
}

#[derive(Debug, Args)]
struct AssetExtractArgs {
    /// Reference returned by `record inspect`.
    reference: String,

    /// Destination for the decoded asset.
    #[arg(long)]
    output: PathBuf,

    /// Maximum source Record bytes read while resolving the reference.
    #[arg(long, default_value_t = DEFAULT_MAX_RECORD_READ_BYTES)]
    max_record_bytes: u64,

    /// Maximum decoded asset bytes written by this command.
    #[arg(long, default_value_t = DEFAULT_MAX_ASSET_BYTES, value_parser = parse_asset_bytes)]
    max_bytes: usize,

    /// Replace an existing destination.
    #[arg(long)]
    force: bool,
}

fn bounded_usize_parser(range: RangeInclusive<u64>) -> RangedU64ValueParser<usize> {
    RangedU64ValueParser::<usize>::new().range(range)
}

fn range_help(description: &str, range: &RangeInclusive<u64>) -> String {
    format!("{description} (valid: {}..={})", range.start(), range.end())
}

fn parse_positive_usize(value: &str) -> Result<usize, String> {
    value
        .parse::<usize>()
        .map_err(|error| format!("invalid byte limit {value:?}: {error}"))
        .and_then(|parsed| {
            if parsed == 0 {
                Err("byte limit must be greater than zero".to_owned())
            } else {
                Ok(parsed)
            }
        })
}

fn parse_asset_bytes(value: &str) -> Result<usize, String> {
    parse_bounded_usize(value, 1, 1024 * 1024 * 1024, "max-bytes")
}

fn parse_debounce_ms(value: &str) -> Result<u64, String> {
    parse_bounded_u64(value, 100, 60_000, "debounce-ms")
}

fn parse_max_wait_ms(value: &str) -> Result<u64, String> {
    parse_bounded_u64(value, 500, 300_000, "max-wait-ms")
}

fn parse_reconcile_secs(value: &str) -> Result<u64, String> {
    parse_bounded_u64(value, 0, 86_400, "reconcile-secs")
}

fn parse_bounded_u64(value: &str, minimum: u64, maximum: u64, name: &str) -> Result<u64, String> {
    let parsed = value
        .parse::<u64>()
        .map_err(|error| format!("invalid {name} {value:?}: {error}"))?;
    if !(minimum..=maximum).contains(&parsed) {
        return Err(format!(
            "{name} must be between {minimum} and {maximum}, inclusive"
        ));
    }
    Ok(parsed)
}

fn parse_bounded_usize(
    value: &str,
    minimum: usize,
    maximum: usize,
    name: &str,
) -> Result<usize, String> {
    let parsed = value
        .parse::<usize>()
        .map_err(|error| format!("invalid {name} {value:?}: {error}"))?;
    if !(minimum..=maximum).contains(&parsed) {
        return Err(format!(
            "{name} must be between {minimum} and {maximum}, inclusive"
        ));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser, error::ErrorKind};

    use super::{
        Cli, LIMIT_RANGE, MAX_CELL_BYTES_RANGE, MAX_OUTPUT_BYTES_RANGE, ROOT_AFTER_HELP,
        TIMEOUT_SECONDS_RANGE,
    };
    use crate::domain::SEMANTIC_ROLES;

    #[test]
    fn root_help_explains_every_semantic_role() {
        for role in SEMANTIC_ROLES {
            assert!(
                ROOT_AFTER_HELP.contains(&format!("  {:26}  {}", role.as_str(), role.meaning())),
                "root Help does not explain Semantic role `{}`",
                role.as_str()
            );
        }
    }

    #[test]
    fn query_help_and_parser_share_single_source_numeric_bounds() {
        let mut root = Cli::command();
        for path in [&["query", "run"][..], &["query", "template", "run"][..]] {
            let mut cmd = root.clone();
            for segment in path {
                cmd = cmd
                    .find_subcommand(segment)
                    .unwrap_or_else(|| panic!("missing subcommand {segment}"))
                    .clone();
            }
            let rendered = cmd.render_long_help().to_string();
            for range in [
                &LIMIT_RANGE,
                &MAX_CELL_BYTES_RANGE,
                &MAX_OUTPUT_BYTES_RANGE,
                &TIMEOUT_SECONDS_RANGE,
            ] {
                let needle = format!("valid: {}..={}", range.start(), range.end());
                assert!(
                    rendered.contains(&needle),
                    "`{}` help missing `{needle}`:\n{rendered}",
                    path.join(" ")
                );
            }
        }
        // Keep root used cleanly.
        let _ = root.render_usage();

        // Valid boundary values parse cleanly on both commands.
        for args in [
            vec![
                "trace-index",
                "query",
                "run",
                "SELECT 1",
                "--limit",
                "1",
                "--max-cell-bytes",
                "1",
                "--max-output-bytes",
                "1024",
                "--timeout-seconds",
                "1",
            ],
            vec![
                "trace-index",
                "query",
                "run",
                "SELECT 1",
                "--limit",
                "10000",
                "--max-cell-bytes",
                "1048576",
                "--max-output-bytes",
                "16777216",
                "--timeout-seconds",
                "300",
            ],
            vec![
                "trace-index",
                "query",
                "template",
                "run",
                "tool-usage",
                "--limit",
                "10000",
                "--max-cell-bytes",
                "1048576",
                "--max-output-bytes",
                "16777216",
                "--timeout-seconds",
                "300",
            ],
        ] {
            Cli::try_parse_from(args).expect("boundary args should parse");
        }

        // Out-of-range values fail with ValueValidation (Clap exit code 2).
        for (flag, bad_value, range) in [
            ("--limit", "0", &LIMIT_RANGE),
            ("--limit", "10001", &LIMIT_RANGE),
            ("--max-cell-bytes", "0", &MAX_CELL_BYTES_RANGE),
            ("--max-cell-bytes", "1048577", &MAX_CELL_BYTES_RANGE),
            ("--max-output-bytes", "1023", &MAX_OUTPUT_BYTES_RANGE),
            ("--max-output-bytes", "16777217", &MAX_OUTPUT_BYTES_RANGE),
            ("--timeout-seconds", "0", &TIMEOUT_SECONDS_RANGE),
            ("--timeout-seconds", "301", &TIMEOUT_SECONDS_RANGE),
        ] {
            for base in [
                vec!["trace-index", "query", "run", "SELECT 1"],
                vec!["trace-index", "query", "template", "run", "tool-usage"],
            ] {
                let mut argv = base;
                argv.push(flag);
                argv.push(bad_value);
                let err = Cli::try_parse_from(&argv).expect_err("out-of-range must fail");
                assert_eq!(err.kind(), ErrorKind::ValueValidation, "{err}");
                assert_eq!(err.exit_code(), 2, "{err}");
                let rendered = err.to_string();
                let expected = format!("{}..={}", range.start(), range.end());
                assert!(
                    rendered.contains(&expected),
                    "error for {flag} {bad_value} missing range `{expected}`: {rendered}"
                );
            }
        }
    }
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// Associate a Session with arbitrary caller-defined JSON (no business schema)
    Metadata {
        #[command(subcommand)]
        command: MetadataCommand,
    },
}

#[derive(Debug, Args)]
struct MetadataTarget {
    /// Runtime owning the native identity (built-in such as codex, pi, claude, antigravity, dsh, traex, workbuddy, kimi, or a custom canonical Runtime slug)
    #[arg(long)]
    runtime: String,
    /// Stable Runtime-native Session id; not the index-local integer `session_id`
    #[arg(long)]
    native_id: String,
}

#[derive(Debug, Subcommand)]
enum MetadataCommand {
    /// Replace the whole JSON document; no merge, history or implicit index sync
    #[command(
        after_help = "Writes only the selected metadata database. The next query sees committed changes.
Use --if-version from get for read-modify-write; a stale version fails without writing.
Example: trace-index session metadata set --runtime pi --native-id SESSION --file metadata.json"
    )]
    Set {
        #[command(flatten)]
        target: MetadataTarget,
        #[arg(long, conflicts_with_all=["file","stdin"], required_unless_present_any=["file","stdin"])]
        json: Option<String>,
        #[arg(long, conflicts_with_all=["json","stdin"])]
        file: Option<PathBuf>,
        #[arg(long, conflicts_with_all=["json","file"])]
        stdin: bool,
        #[arg(long)]
        if_version: Option<i64>,
    },
    /// Read one whole document and its version; absence is found=false, JSON null is found=true
    #[command(
        after_help = "Reads only the selected metadata store, without creating it. Returns one whole document.\n--db does not change the metadata store. For bounded field reads use query run.\nExample: trace-index session metadata get --runtime pi --native-id SESSION"
    )]
    Get {
        #[command(flatten)]
        target: MetadataTarget,
    },
    /// Remove the association, retaining its version; does not delete trace or index data
    #[command(
        after_help = "Writes only the selected metadata store, preserving its deletion version.\nAn absent association is a no-op. The deleted document has no history recovery.\nExample: trace-index session metadata delete --runtime pi --native-id SESSION --if-version VERSION"
    )]
    Delete {
        #[command(flatten)]
        target: MetadataTarget,
        #[arg(long)]
        if_version: Option<i64>,
    },
}
