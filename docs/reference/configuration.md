---
title: Configuration Reference
description: Configuration schema, path resolution, defaults, provenance, and precedence.
---

# Configuration Reference

Trace Index configuration selects the rebuildable database, the trace roots used when `index sync` or `index watch run` receives no positional paths (and by `index watch install`), and the database-wide indexing policy. Runtime adapters are detected from Source contents; a root does not select an adapter.

The default configuration path is `$XDG_CONFIG_HOME/trace-index/config.toml`, falling back to `$HOME/.config/trace-index/config.toml`. If no configuration exists, built-in defaults remain usable and the root list is empty.

The default database path is `$XDG_DATA_HOME/trace-index/index.sqlite`, falling back to `$HOME/.local/share/trace-index/index.sqlite`.

```toml
schema_version = 1
database = "~/.local/share/trace-index/index.sqlite"

[indexing]
max_indexed_record_bytes = 16777216
max_published_text_bytes = 65536

[[roots]]
label = "personal-codex"
path = "~/.codex/sessions"

[[roots]]
label = "work-claude"
path = "~/.claude/projects"
```

Fields:

- `schema_version`: configuration contract version. It defaults to `1` for compatibility with files created before this field existed; new files write it explicitly.
- `database`: optional path to the rebuildable SQLite index.
- `metadata_database`: optional path to independent persistent caller-owned Session metadata. It is not derived from `database` or `--db`.
- `update_check`: optional boolean controlling passive checks on `index status` and `config check` and explicit capability checks through `update --check --cached` (defaults to `true`; also disabled when `TRACE_INDEX_NO_UPDATE_CHECK=1` or `CI` is set). Read queries (`query`, `schema`, `docs`, `record`, `asset`, `session`) and `index sync` never perform update checks or emit update notices. Older CLI versions reject `update_check` under the unknown-field rule.
- `indexing.max_indexed_record_bytes`: maximum bytes retained and parsed for one JSONL Record. The built-in value is `16777216`.
- `indexing.max_published_text_bytes`: maximum UTF-8 bytes published for one Semantic text value. The built-in value is `65536`.
- `roots`: zero or more Source files or directories recursively searched for `.jsonl` and supported Zstandard-compressed Sources (see [Supported Trace Formats](supported-traces.md)).
- `roots[].label`: optional diagnostic label. It does not select the Runtime Adapter.
- `roots[].path`: Source file or directory path.
- `roots[].converter`: optional command argv array (executed directly without a shell) for translating non-standard local files under this root into `trace-index/v1` canonical JSONL during explicit write operations (`index sync` and `index watch`).
- `roots[].include`: required non-empty glob pattern list when `roots[].converter` is set (forbidden otherwise). Wildcards `*` (matching any sequence of characters) and `?` (matching one character) are supported. Patterns containing `/` match paths relative to the root; bare patterns such as `*.json` match file names at any depth.
- `roots[].converter_timeout_secs`: optional per-file converter execution timeout in seconds (defaults to `30`; requires `roots[].converter`).
- `roots[].converter_max_output_bytes`: optional maximum stdout byte budget per converted file (defaults to `67108864`, 64 MiB; requires `roots[].converter`).

`roots[].name` from configuration files created by Trace Index 0.1.0 remains accepted as an alias for `label`; new files write `label`.

Unknown fields, an unsupported `schema_version`, zero indexing limits, empty paths, and duplicate resolved root paths are errors.

## Paths

Every path returned by `config show` is absolute.

- Relative paths in the configuration file are resolved against that file's directory.
- Relative `--config`, `--db`, `TRACE_INDEX_CONFIG`, and `TRACE_INDEX_DB` paths are resolved against the process working directory.
- Empty `TRACE_INDEX_CONFIG` and `TRACE_INDEX_DB` values are errors because they are explicit overrides; empty XDG variables are ignored.
- A leading `~` or `~/` expands to the current home directory. Other user-home forms such as `~other` are rejected.
- `XDG_CONFIG_HOME` and `XDG_DATA_HOME`, when non-empty, must be absolute.

Paths are not canonicalized during loading because a database or root may not exist yet. `config check`, `index sync`, and `index watch run` canonicalize existing roots when they need physical identity.

## Metadata storage

`metadata_database` optionally selects persistent caller-owned Session data. Its path is resolved like `database`, but independently: `--metadata-db` > `TRACE_INDEX_METADATA_DB` > `metadata_database` > the platform data directory plus `trace-index/metadata.sqlite`. Changing `--db` does not change this selection. `config show` reports both absolute paths and origins; the files must differ. `config init --metadata-db PATH` records an explicit metadata path without creating the store. `config check` validates an existing store read-only; absence is normal before its first write. See [Session Metadata](../how-to/session-metadata.md).

Older CLI versions reject a configuration containing `metadata_database` under their existing unknown-field rule. Use version 0.3.0 or later for this field; old configurations without it remain valid.

## Precedence and provenance

The configuration file is selected in this order:

1. `--config`
2. `TRACE_INDEX_CONFIG`
3. the platform default configuration path

The database is selected independently:

1. `--db`
2. `TRACE_INDEX_DB`
3. `database` in the selected file
4. the platform default database path

Indexing limits for a new or empty database come from `[indexing]` and then built-in defaults. After a database contains Sources, its stored policy is authoritative and ordinary synchronization reuses it. The two `index sync --max-*-bytes` flags are explicit one-run requests; a request that conflicts with a non-empty database is rejected.

Positional `index sync PATHS...` and `index watch run PATHS...` replace configured roots for that invocation. There is no environment-variable root list.

`config show` returns resolved absolute configuration values together with `cli`, `environment`, `file`, or `default` origin metadata. For indexing limits, these are the values that would initialize a new or empty database. The command does not open the database; use `index status` for an established policy.

## Indexing policy consistency

The two indexing limits change which Source content becomes a published fact, so the first synchronization stores them as one database-wide policy. The database is the single owner of that policy after it contains Sources; changing `[indexing]` affects new or empty databases, not existing indexed facts. A conflicting CLI override is rejected. Create a new database and reindex every Source when changing policy; `--rebuild` does not change the policy at any scope.

`index status` and every synchronization report return the stored policy.

## External root converters

When a local tool writes non-standard files that cannot be indexed directly by a built-in Adapter, a `[[roots]]` entry may declare an explicit `converter` command array and `include` glob patterns:

```toml
[[roots]]
label = "custom-ide"
path = "~/.local/share/custom-ide/chats"
include = ["*.json"]
converter = ["/path/to/custom-to-canonical", "--strict"]
converter_timeout_secs = 30
converter_max_output_bytes = 67108864
```

Converter execution protocol:

- **Write-path only**: converters run only during explicit `index sync` and `index watch` batches. Read commands (`query`, `render`, `record inspect`, `record verify`, `index status`) never execute external commands.
- **Invocation**: `trace-index` executes `converter[0]` directly without a shell, passing `[converter[1..], <raw_file_path>]`, closed stdin, and environment variables `TRACE_INDEX_SOURCE_PATH` and `TRACE_INDEX_ROOT_LABEL`. If `converter[0]` starts with `~` or contains a path separator, it is resolved relative to `config.toml`; bare executable names use `PATH`.
- **Exit and stdout contract**: exit `0` with newline-terminated `trace-index/v1` canonical JSONL succeeds; exit `0` with empty stdout skips the file without error (useful for metadata files such as `state.json`); non-zero exit, timeout, oversized output, or non-canonical output fails that Source without overwriting previously materialized evidence.
- **Managed materialization and incremental caching**: validated outputs are atomically persisted under `<database>.converted/` alongside a metadata cache keyed by `(raw_path, size, mtime, converter_command)`. Unchanged inputs skip converter execution completely unless `--rebuild` is passed. `record verify` verifies the materialized file directly and deterministically.

## User SQL templates

Optional custom `.sql` query templates may be placed in `<config_dir>/templates/*.sql` (the `templates` subdirectory beside the resolved configuration file; the current working directory is never searched). Each file starts with a `/* trace-index-template ... */` TOML metadata comment block (`name`, `description`, optional `min_format`, `default_limit`, and `[params.<name>]`) followed by a single read-only SQL statement with native `:param` placeholders and optional `-- #if <param>` / `-- #if !<param>` / `-- #if <param>=<value>` (for `enum` or `string` parameters without whitespace) / `-- #else` / `-- #endif` line conditionals. User template names must be unique across user files and cannot shadow built-in template names.

## Configuration commands

- `config init` creates and validates one file without overwriting, creating a database, or synchronizing traces. It records the built-in initial indexing values; an existing non-empty database still owns its established policy. `--root PATH` is repeatable, `--discover` adds only standard Runtime roots that currently exist, and `--db` writes an initial database path.
- `config show` resolves values and reports their origins without inspecting the filesystem.
- `config check` performs a read-only preflight of configured root existence, type, converter executable availability (`converter_unavailable`), canonical duplication, database path ancestry, existing database Storage Format compatibility (`database_format_upgrade_required` warning when an existing index uses an older format), metadata store readability, and user SQL templates in `<config_dir>/templates/*.sql`. Parse and schema errors exit before a report. In a returned report, Error issues make `valid` false and cause exit 1; Warning-only reports exit 0. `configured_sync_ready` additionally requires at least one configured root.
